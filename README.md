# dejavu

dejavu searches the history of your coding agents. Claude Code, Codex, Pi, omp, OpenCode, Droid, OpenClaw, Hermes and agy each keep their sessions in their own place and format. One `dejavu` command searches all of them, so you can find what you decided last week, the command that fixed a build, an error you have seen before, or where you left off yesterday.

It is built for agents first. An agent in a new session can find the earlier one, read the part that matters, and check it against the code as it is now. You can run the same commands in a terminal.

dejavu also searches agent memory: Claude Code's memory files and the pages of [wiki-memory](https://github.com/safzanpirani/wiki-memory), a long-term memory for agents by the same author. With an embeddings key it finds those pages by meaning as well as by keyword. wiki-memory writes the pages and dejavu searches them; [Search agent memory](#search-agent-memory) shows how they fit together.

Everything runs on your machine. dejavu keeps a SQLite index in `~/.cache/dejavu/` and brings it up to date before each search by reading only what changed since the last one, which usually takes well under a second. Three commands send data elsewhere, and only when you run them: `dejavu query` sends one session to a model (Codex with `gpt-6-luna` by default), `dejavu recall` sends the opening prompts and matching excerpts of candidate sessions to TypeSafe's Jev model, and `dejavu memory search` sends passages to an embeddings API once you store a key. Search results can contain passwords or personal data that appeared in a session, so treat the output as private.

## Quick start

dejavu is one native binary, with no Bun, Node or other runtime to install. Get it from npm:

```bash
npm install -g @safzanpirani/dejavu
# or
bun add -g @safzanpirani/dejavu
```

The package downloads the binary for your platform from the matching GitHub release and checks its checksum. Bun skips install scripts for untrusted packages, so with Bun the first `dejavu` run downloads the binary instead. On a platform with no verified binary, the launcher says so and exits.

You can also download a binary from the [latest release](https://github.com/safzanpirani/dejavu/releases/latest) and put it on your `PATH`:

```bash
curl -fsSL -o ~/.local/bin/dejavu https://github.com/safzanpirani/dejavu/releases/latest/download/dejavu-darwin-arm64
chmod +x ~/.local/bin/dejavu
ln -sf dejavu ~/.local/bin/deja
```

Releases include `dejavu-darwin-arm64`, `dejavu-darwin-x64`, `dejavu-linux-x64`, `dejavu-linux-arm64` and `dejavu-windows-x64.exe`, with SHA-256 sums in `checksums.txt`.

To build from source, install [Rust](https://rustup.rs/) 1.88 or newer, clone the repository, and run one of these:

```bash
cargo build --release      # the binary lands in ./target/release/dejavu
scripts/install-local.sh   # builds it and installs dejavu and deja in ~/.local/bin; DEST picks another folder
```

`deja` is an older name for the same command, kept so existing scripts and agent instructions still work.

### First commands

```bash
dejavu 'Cannot find module'                                     # an exact phrase, in every agent's history
dejavu find deployment timeout --since 2w                       # sessions that mention all of these words
dejavu show '<locator from search results>' --around timeout    # the part of a session around a word
dejavu transcript '<locator from search results>'               # a whole session, turn by turn
dejavu query '<locator from search results>' 'What did we decide?'   # ask a model about one session
dejavu scrub '<locator from search results>' --drop 12 --pattern secret-host   # redact a session in place
dejavu memory search 'deployment boundary'                      # agent memory and wiki pages
```

Each result names the session it came from with a locator: a file path, or a URL for agents that keep sessions in a database. `show`, `transcript`, `query` and `profile` also accept a bare session ID. It resolves through the index to that session's own transcript, never a Claude subagent transcript stored under it.

Results from `search`, `find`, `recall` and `last` also carry an address, such as `dejavu://claude/2d695265-2734-49cd-be54-3ac3d6480ce9`. An address names a session by its agent and ID, so it keeps working when the transcript file moves. Use it in notes and commit messages; it works anywhere a locator does. A transcript stored under a session, such as a subagent's, adds its path without `.jsonl` (`dejavu://claude/<id>/subagents/agent-1`). An address that ends in `#event-N` makes `transcript` start at event N. A result whose path holds no session ID has no address.

`dejavu query` needs the `codex` CLI, signed in with access to `gpt-6-luna`. `--harness ruddr` uses an installed Ruddr and its provider login instead, and `--model provider/id` keeps the older HTTP and Pi transports. `search`, `find`, `show` and the memory commands never call a chat model. `memory search` calls an embeddings API only after you store a key for it (see [Search memory by meaning](#search-memory-by-meaning)).

## What it reads

dejavu looks for each agent's history in its usual place:

| Agent | Local data | Selected by |
| --- | --- | --- |
| Claude Code | JSONL transcripts under `~/.claude/projects` | `CLAUDE_CONFIG_DIR` → `$CLAUDE_CONFIG_DIR/projects` |
| Codex | JSONL transcripts under `~/.codex/sessions` and archived rollouts under `~/.codex/archived_sessions` | `CODEX_HOME` → `$CODEX_HOME/sessions` and `$CODEX_HOME/archived_sessions` |
| Pi | JSONL transcripts under `~/.pi/agent/sessions` and sibling profiles such as `~/.pi/juna/sessions` | `PI_CODING_AGENT_DIR` → `$PI_CODING_AGENT_DIR/sessions` |
| omp (oh-my-pi) | Pi-format JSONL transcripts under `~/.omp/agent/sessions` and named profiles under `~/.omp/profiles/<name>/agent/sessions` | Home directory only. omp also honors `PI_CODING_AGENT_DIR`, which Dejavu reads as Pi's store |
| OpenCode | SQLite databases under `~/.local/share/opencode`, in the legacy `part` schema or the v2 `session_message` schema | `XDG_DATA_HOME` → `$XDG_DATA_HOME/opencode/*.db`; `OPENCODE_DB` → that one database |
| Factory Droid | JSONL transcripts under `~/.factory/sessions`; only `*.jsonl` session files are read | `FACTORY_HOME_OVERRIDE` → `$FACTORY_HOME_OVERRIDE/.factory/sessions` |
| OpenClaw | Each agent's SQLite database at `~/.openclaw/agents/<agent>/agent/openclaw-agent.sqlite`. Only the transcript tables are read; the same file holds OpenClaw's auth profiles, which Dejavu never queries | `OPENCLAW_STATE_DIR` → `$OPENCLAW_STATE_DIR/agents/*/agent/openclaw-agent.sqlite` |
| Hermes Agent | The `sessions` and `messages` tables of `~/.hermes/state.db` | `HERMES_HOME` → `$HERMES_HOME/state.db` |
| agy (Antigravity CLI) | One JSONL step log per conversation at `~/.gemini/antigravity-cli/brain/<id>/.system_generated/logs/transcript_full.jsonl` (else `transcript.jsonl`); the project comes from `conversation_summaries.db`, else `history.jsonl` | Home directory only; agy reads no variable for it |

The variable in the last column is the one the agent itself uses; omp and agy have none. When it is set, dejavu searches that location instead of the home-directory default, never both. Two people who share one Unix account with separate agent folders therefore each search only their own history.

It also reads Claude Code Markdown memory under `~/.claude/projects/*/memory/`. Set `CLAUDE_CONFIG_DIR` or pass `--root` to use another Claude store.

## Commands

### Search for an exact phrase

```bash
dejavu search --source codex session-recall.ts --max-parallel 4 --json
```

The explicit `dejavu search PHRASE` command and bare `dejavu PHRASE` search the same phrase. Use `dejavu -- search` or `dejavu search search` to search for the literal word `search`. A quoted phrase such as `dejavu "search failed"` also stays literal.

Search uses case-insensitive fixed-string matching. Spaces form one exact phrase. The default source is `all`. Use `--source claude|codex|pi|omp|opencode|droid|openclaw|hermes|agy` to narrow the search. `--project payments-api` (`-p`) keeps transcripts whose project path contains the text, matched as `find --project` matches it.

The index preserves literal phrase semantics and excludes reasoning, developer instructions, and tool output. Match counts are occurrences in visible message text. Pass `--no-index` to use the direct filesystem and SQLite scanners, which count raw transcript lines and rank differently.

`--since 2w` (or `YYYY-MM-DD`, `7d`, `3m`) keeps only messages dated on or after the cutoff; counts and snippets come from those messages. `--tools` also matches tool-call inputs, such as a URL passed to a skill or a shell command, and tool results, such as an error a command printed; it returns them as `tool` snippets (a result reads `<tool> result: <output>`). The index holds only visible messages, so `--tools` scans JSONL transcripts directly and takes seconds instead of milliseconds. OpenCode tool calls are not searched.

Each result includes its source, date, project, match count, snippets, and locator. JSONL sources return file paths. OpenCode returns `opencode://...#session-id` locators, OpenClaw `openclaw://...#session-id`, and Hermes `hermes://...#session-id`. OpenClaw stores Pi-format entries and Hermes stores chat rows; Dejavu renders both as Pi transcripts, so every command reads them. `scrub` refuses them, because Dejavu opens those databases read-only. OpenClaw cards print `openclaw resume <session key>` and Hermes cards `hermes --resume <id>`.

### Find a session from a few terms

```bash
dejavu find workshop codex colleagues
dejavu find deployment timeout --project payments-api --since 2w
```

`find` looks for sessions that contain all of the given words, each matched literally.

- **Ranking:** a match in a user message ranks above one in an assistant message. Harness instruction blocks and command wrappers don't count as user matches or as opening prompts. Counts include every matching visible message in a session, including dialogue after large tool logs.
- **Dates:** `--since` uses the newest matching message's date, or the session's activity when the matching messages have no date. A resumed session can match even when its file name is older than the cutoff.
- **Projects:** OpenCode results keep the session's project folder, and `--project` filters on it.
- **Excerpts:** each one centers on the first matching word and is at most 240 characters, with an ellipsis on each cut side. The opening prompt and the `last` card cap their preview at 300 characters; read the whole prompt with `transcript --full`.
- **Short words:** words of three characters or more pick the candidate sessions from the index, then shorter words are checked inside those sessions. A query of only short words scans the transcripts directly.
- **Candidate limit:** source, project and date filters run first, then at most 40 candidates are scored. When more qualify, JSON sets `truncated: true` and stderr suggests narrower filters.
- **Output:** each result has the opening prompt, the matching messages, the transcript path, and a resume command when the agent has one.
- **Color:** in a terminal, `search` and `find` color each agent, highlight the search words, render Markdown in excerpts and indent multi-line excerpts. Piped output stays plain. `--color` and `--no-color` override that. Stderr is colored only in a terminal, and any `NO_COLOR` value turns it off; `--no-color` turns off stderr color too, while `--color` forces only stdout color.

### Recall a session from a description

```bash
dejavu recall 'where we wired the Factory subscription into omp'
dejavu recall 'the WAF 403 quarantine fix' -k cliproxy --since 3m --json
```

`recall` finds sessions by meaning when you do not remember exact terms. It takes up to six words from the description, longest first, after dropping stopwords and numbers, and adds every `-k` term. `find` runs once per term, so a candidate needs to match only one of them. Candidates rank by how many terms they matched, then by `find`'s score, and the top 30 (`--candidates N`) go to TypeSafe's Jev model. Jev reads each session's opening prompt and match excerpts and returns the probability that the session is the one described. Sessions at or above `--threshold` (default 0.2) print best first, with that probability as `relevance`.

`recall` is the one search command that uses a model. It reads the TypeSafe key from `TYPESAFE_API_KEY`, else from `omp token typesafe` (the key `omp login typesafe` stores), and needs no key when no candidate matches. `TYPESAFE_BASE_URL` overrides the endpoint and `--model` the Jev model (default `jev-latest`). Jev bills input tokens only, at $42 per billion; a 30-candidate recall uses about 15,000 tokens, under $0.001. Up to `--max-parallel` requests of ten sessions each run at once. The JSON output reports `inputTokens`, `costUsd`, and the versioned `model` that answered. Session text leaves the machine only in this command.

### Read a transcript

```bash
dejavu show '<locator>'
dejavu show '<locator>' --around database
```

`show` renders user and assistant turns without model usage. It summarizes tool calls and truncates long messages by default. Pass `--full` to disable truncation.

Use `show --no-tools` to remove tool summaries and tool-only turns. `--around` then counts only the remaining dialogue turns. Matching excerpts center on the first case-insensitive occurrence and mark cut sides with `…`. `--max-chars N` changes the 700-character message limit in text and JSON output; the ` [...]` marker is additional. `--no-toolcalls` is an alias for `--no-tools` in both `show` and `transcript`.

### Pack search results into bounded excerpts

```bash
dejavu pack deployment timeout --project payments-api --budget-chars 8000 --json
dejavu pack database --context 1 --limit 3 --exclude-session '<session ID or locator>'
```

`pack` finds sessions the way `find` does and returns the user and assistant turns around each match, within a character budget. It uses no model.

- **Defaults:** three sessions, two neighboring dialogue events per match, 1,200 characters per event and 12,000 event-body characters for the whole pack. `--context 0` returns only the matching events.
- **Choosing what fits:** pack ranks match neighborhoods by how dense the matches are and gives user turns extra weight. It picks fewer events before splitting the budget, keeps room for metadata, and aims for at least 200 body characters per excerpt. Overlapping picks merge, events come back in transcript order, and a long matching event shows the region around a search word. A very small budget can shorten or leave out matches.
- **Filters:** the `find` filters (`--source`, `--project`, `--since`, `--user`), `--no-index` and `--max-parallel`. `--exclude-session` takes a locator or session ID and can repeat. Search scores no more than 40 ranked candidates, so counts describe those candidates, not every stored session. Results keep the relaxed search words and report stores and sessions it could not read.
- **The current session is skipped** when the agent names it in `CODEX_THREAD_ID`, `CLAUDE_CODE_SESSION_ID`, `CLAUDE_SESSION_ID`, `ANTIGRAVITY_CONVERSATION_ID` or `DROID_SESSION_ID`. Droid sets no session ID itself: a SessionStart hook can export `DROID_SESSION_ID` by writing it to Droid's `CLAUDE_ENV_FILE`. Without it, the current Droid session is the newest transcript in the working-directory folder of the `droid` parent process.

Pack JSON is compact and keeps event metadata. The budget counts body characters only; locators, metadata and JSON encoding come on top. Each excerpt carries its locator and original event IDs.

- `omitted` lists, per loaded session, how many events and match neighborhoods were left out, with a locator and `nextEvent`. A neighborhood counts as left out when its matching event is missing; a partial one can drop context events while keeping the match.
- `window.clipped` lists shortened fields and their character offsets, and `window.nextEvent` names the first left-out excerpt event.
- Read on with `transcript '<locator>' --from-event N`, or get a shortened event back whole with `transcript '<locator>' --full --from-event N --limit 1`. Reading on shows the conversation from that event; it does not apply the pack's match filter.

### Continue where a session left off

```bash
dejavu last                         # session that wrote text pasted here, else newest in this Git repo
dejavu last --list -n 5             # cards for the five newest
dejavu last auth refactor           # find's best match for the terms
dejavu last '<locator or session ID>'
dejavu last --said '<a line from an earlier reply>'
dejavu last --anywhere --since 1d --json
```

`last` prints a session card (date, source, project, opening prompt, last user request, transcript and resume command) and the newest user and assistant turns that fit a budget. Injected harness messages such as task notifications are left out. It uses no model.

How it picks the session:

1. **Pasted text.** With no argument it reads the newest prompts of the session running it. If one holds lines of an earlier assistant reply, as when you paste the end of an old session under "continue this chat", `last` picks the session whose replies contain at least two of those lines (one when only one line is long enough), in any project. The output then starts with "Picked by pasted text". Lines compare as words, so Markdown the terminal rendered away, indentation and wrapping don't matter, and a session that only quotes the text in a user prompt doesn't count. `--said TEXT` runs the same lookup on text you give.
2. **This repo.** Otherwise it picks the newest session whose project is the current Git work tree or a folder below it, else the current folder. `--project SUBSTR` matches project paths containing SUBSTR instead, and `--anywhere` drops the project filter; both skip the pasted-text lookup.
3. **Words.** Given words, it ranks sessions the way `find` does in the current repo, then across every project when the repo has no match. A quoted sentence counts as separate words.
4. **A locator or session ID** picks that session directly, even the current one.

Subagent transcripts (Claude's `<id>/subagents/`, pi's and omp's `<session>/<agent>.jsonl`) are never listed as sessions. The current session is skipped, so "last" means the one before this one: the session named in `PI_SESSION_FILE`, `PI_SESSION_ID` (omp), `CODEX_THREAD_ID`, `CLAUDE_CODE_SESSION_ID`, `CLAUDE_SESSION_ID`, `ANTIGRAVITY_CONVERSATION_ID` or `DROID_SESSION_ID`, and the current Droid session found the way `pack` finds it. `--exclude-session` skips more.

The tail is the newest 12 events within 8,000 body characters, at most 1,500 per event; `--turns`, `--budget-chars` and `--max-chars` change those limits. `--tools` adds tool calls and results at `--tool-chars` (default 400) each, and `--list` prints only the cards. The output ends with a `transcript --from-event` command for earlier turns.

### View a transcript turn by turn

```bash
dejavu transcript '<locator>'
dejavu transcript '<locator>' --full --thinking
dejavu transcript '<locator>' --no-tools --json
```

`transcript` renders the full conversation with labeled `USER` and `ASSISTANT` turns, timestamps, every tool call with its input, and every tool result. It works the same way for Claude, Codex, Pi, omp, OpenCode, Droid, and agy sessions. agy records tool calls without IDs, so each result pairs with the next unanswered call of the reply before it. A compaction summary appears as a user turn where the compaction happened; Droid and Codex summaries start with `[Compaction summary`. Tool inputs and outputs are truncated by default. Pass `--full` to print everything, `--thinking` to include model reasoning, and `--no-tools` to hide tool activity. Colors are on when stdout is a terminal, and message bodies render as Markdown (headings, emphasis, inline code, code blocks, lists, quotes, links, and tables). `last` does the same for its card and tail. Use `--color` or `--no-color` to override.

```bash
dejavu transcript '<locator>' --no-tools --max-chars 1500 --budget-chars 8000 --json
dejavu transcript '<locator>' --tool-chars 400 --from-event 20 --limit 10 --json
```

Explicit `--max-chars`, `--tool-chars`, and `--budget-chars` limits apply to JSON as well as text. `--max-chars` caps dialogue and thinking bodies; `--tool-chars` caps each tool input and output. Character budgets count JavaScript string characters in event bodies, including truncation ellipses, and exclude JSON encoding, formatting, labels, and metadata. A shortened structured tool input becomes a preview string, identified by its `window.clipped` record. No original transcript data is changed.

`--from-event N` is inclusive and accepts zero. `--limit N` bounds the event count after filtering. Event IDs remain stable across filters; `window.nextEvent` is the next event to request or `null` at the end. Shortened content must be recovered separately using `--full --from-event N --limit 1` (add `--thinking` for reasoning events). `--full` accepts pagination but cannot be combined with character limits. Without explicit bounds, JSON remains complete. Text keeps its original display limits; when character bounds are supplied, unspecified dialogue/tool limits default to 1,200/600 characters.

### Profile tool activity

```bash
dejavu profile '<transcript-locator>' --json
dejavu profile --project dejavu --since 7d --limit 10 --json
dejavu profile '<transcript-locator>' --explain --json
```

The default is deterministic and invokes no model. It measures outer calls, result characters, identical-input repeats, error flags, observation calls, and recognizable nested `tools.name()` call sites. JSON preserves event IDs for inspection with `dejavu transcript`; it omits raw prompts, inputs, and outputs. `--output-threshold N` changes the oversized-result threshold from 10,000 characters.

Repeated calls are candidates for review, not proven waste. Nested call sites are lexical hints, not executed counts; aliases, loops, templates, and computed access limit coverage. First-result latency includes waiting and is not model reasoning time. Project mode selects sessions by their last indexed visible-message date and measures each entire selected session. Check `omittedSessions` and `diagnostics` for coverage limits. Exit 1 signals skipped sources or an explanation failure even when measurements are available.

`--explain` sends only bounded metrics and event references to the selected query model. It defaults to Codex exec with `gpt-6-luna` at medium reasoning and accepts the same `--harness`, `--model`, `--effort`, and persistent defaults as `query`. It requires authentication for the selected provider and may incur model usage. Observations must cite supplied event IDs and remain separate from measurements. An explanation failure preserves the deterministic report.

### Redact a transcript

```bash
dejavu transcript '<locator>'                       # note the #N event numbers
dejavu scrub '<locator>' --drop 12 --drop 30-34 --dry-run
dejavu scrub '<locator>' --drop 12 --pattern "secret-host" --pattern "api key"
```

`scrub` edits the transcript in place after writing a `.bak-<epoch>` copy next to it. `--drop` replaces the content of the numbered events from `dejavu transcript` with a placeholder while keeping ids, types, and parent links intact, so the session still resumes. Dropping a tool call also drops its result. `--pattern` removes every line that contains the text, case-insensitively, from every string field in every record, including tool result copies stored outside the message and branches that are no longer active. `--placeholder` changes the replacement text and `--dry-run` reports without writing. Claude, Codex, Pi, and Droid files are rewritten line by line; OpenCode rows are updated in a transaction after the database file is copied. agy conversations are refused, because agy keeps further copies in `transcript.jsonl`, `logs/chunks/`, and a binary `conversations/<id>.db`.

### Search agent memory

```bash
dejavu memory list
dejavu memory list --files
dejavu memory search deploy staging --json
dejavu memory search mbx -p dejavu --type feedback
dejavu memory show '<project or file selector>'
```

Memory search stays separate from transcript search. Memory files contain curated facts instead of conversation turns. `memory search` reads every project's memory under the Claude projects root in one pass. Each word is a term, and a file must contain all of them. Files whose name, frontmatter `name`, or `description` contain the terms rank first. Each result carries the frontmatter `description` and `type`, so you can pick the right fact without opening the file. `-p` limits the search to projects whose key contains a substring, and `--type` keeps one frontmatter type (`user`, `feedback`, `project`, or `reference`).

`memory search` and `memory embed` also read the agent wiki: every `*.md` page directly in the wiki's `pages/` folder. A wiki result has `source` `wiki` and project `wiki`, its `title` and `summary` stand in for `name` and `description`, and its `kind` is its type; text output names it `wiki:<slug>`. `-p` matches a page whose `scope` path (as written or as a Claude project key) contains the substring. When wiki pages and memory files both match, the wiki pages list first. A page is never read, searched, or sent when its frontmatter has a `gated` key in any spelling and with any value (`gated:`, `"gated":`, `{gated: no}`), when `DO NOT READ UNLESS` appears in its file name or anywhere in its frontmatter, or when its frontmatter is missing, never closes, or has a line that is not `key: value`, a list item, an indented continuation, a comment, or blank. Every page is read and checked on each sync, so a page gated in place loses its stored passages. The wiki's `index.md`, `log.md`, `SCHEMA.md`, and anything outside `pages/` (such as `inbox/`) are skipped too.

[wiki-memory](https://github.com/safzanpirani/wiki-memory) writes these pages, and its README describes how the two tools work together. dejavu finds the wiki in this order: `$WIKI_HOME`; the `WIKI_HOME` line of wiki-memory's settings file (`$WIKI_CONFIG/env`, default `~/.config/wiki-memory/env`); `~/.local/share/agent-wiki`; and wiki-memory's default `~/.local/share/wiki-memory/wiki` when only that one exists. When `dejavu` is on the `PATH`, wiki-memory's session block tells agents to use `dejavu memory search`.

#### Search memory by meaning

Keyword search misses a note that uses other words than the query. With an embeddings API key stored, `memory search` also matches by meaning, so `storage is full` finds a note that only says "the root partition ran out of room".

```bash
mkdir -p ~/.config/dejavu && (umask 077; cat > ~/.config/dejavu/embed-key)   # paste the key, then Ctrl-D
dejavu memory embed            # embed new and edited passages
dejavu memory embed --status   # queue counts, nothing sent
dejavu memory search storage is full
dejavu memory search storage is full --no-semantic   # keywords only, no network
```

The feature is off until that key file exists or `DEJAVU_EMBED_KEY` is set. The file may hold several keys, one per line: a rate-limited key (HTTP 429) hands over to the next, and a key the provider refuses (401, 403) is skipped for that run. Batch jobs always use the first key. Dejavu never uses a key from another variable such as `GEMINI_API_KEY`, so memory text leaves the machine only after this setup step.

The default provider is Gemini with `gemini-embedding-2` at 768 dimensions. Any OpenAI-compatible `/embeddings` endpoint works too:

| Variable | Default |
|---|---|
| `DEJAVU_EMBED_BASE_URL` | `https://generativelanguage.googleapis.com/v1beta/openai` |
| `DEJAVU_EMBED_MODEL` | `gemini-embedding-2` |
| `DEJAVU_EMBED_DIMS` | `768` |
| `DEJAVU_EMBED_API` | `gemini` for the Google host, else `openai` |
| `DEJAVU_EMBED_BATCH` | on; `0` always uses the standard endpoint |
| `DEJAVU_EMBED_KEY_FILE` | `~/.config/dejavu/embed-key` |

`memory embed` splits each memory file into passages at headings and paragraphs and sends the new or edited ones. On a paid Gemini key they go through the Batch API at half the standard price. Google returns batch results within 24 hours, and a later `memory embed`, `index update`, or `memory search` collects them. Until then the passage is found by keyword only. A key without batch access (Gemini's free tier, other providers) and `--now` use the standard endpoint, and `memory embed` waits out rate limits. Google may use free-tier content to improve its products, so use a paid key for private notes.

Each passage is tracked by a hash of its text. An unchanged passage is never sent twice. An edited or deleted passage loses its vector in the same update, so a search cannot return old wording. A new title, summary or description alone re-embeds nothing: the passages keep the vectors made with the old one, and the new one is used the next time they are embedded. A batch result for a passage that changed while the batch was out is discarded. Changing the model or the dimensions re-embeds everything.

These are never sent: `MEMORY.md` index files, gated files (`DO NOT READ UNLESS` in the file name, frontmatter `name`, or `description`), gated or malformed wiki pages (see above), files outside the wiki's `pages/` directory, and passages that look like they hold a credential. `memory embed` reports wiki pages on their own line (`wiki` in JSON); `status` counts memory files and wiki pages together.

To stop searching or embedding some files, list them in `~/.config/dejavu/memory-rules` (`DEJAVU_MEMORY_RULES` moves it), one `<action> <pattern>` per line, `#` for comments. The last matching line wins.

```
off ~/.claude/projects/          # old Claude memory: not searched, vectors kept
skip wiki:gta6-*                 # keyword search only; never sent
freeze wiki:feedback-*           # keep current vectors; edits are not re-embedded
```

- `off`: the file is not searched or embedded. Its stored vectors stay, so removing the rule re-embeds only passages edited meanwhile.
- `skip`: the file is searched by keyword only. Its vectors are dropped and its text is never sent.
- `freeze`: the file keeps the vectors it has and is not re-embedded when edited. A frozen file that becomes gated still loses its vectors.

A pattern is a path glob (`~/` for home, `*` within one path segment, `**` across segments, a trailing `/` for a whole directory) or `wiki:<slug glob>` for wiki pages; matching ignores case. A rule that holds a file back also applies when its passages are queued again, by a model change or `--retry-failed`. A malformed rules file stops `memory search` and `memory embed` with an error. `memory embed --status` prints how many files each action covers.

Vectors are stored in the index database and compared by exact cosine similarity on each search; there is no vector database to run. They survive `index rebuild`. A search embeds the query, ranks files by their closest passage, and merges that ranking with the keyword ranking by reciprocal rank. Each JSON result says how it matched in `match` (`keyword`, `semantic`, or `both`) and carries the `similarity` of its closest passage. A semantic-only result has `count` 0 and that passage as its snippets. If the provider cannot be reached, the keyword results print with a note on stderr. The query is not the only text a search sends: at most every 10 minutes it also collects finished batches and embeds up to 200 passages still waiting, so new notes become searchable without `memory embed`.

### Query one session

`dejavu query` follows the source's conversation structure. It removes reasoning, developer instructions, and tool output before it calls the model. Large sessions use windows around the question terms.

The default is `codex exec --model gpt-6-luna` with medium reasoning and the OpenAI provider. It uses Codex's existing authentication, ignores user config overrides, disables project/skill instructions, and runs ephemerally in an isolated temporary directory with a read-only sandbox. Transcript text goes through stdin. The final answer comes from Codex's output file, which is deleted with the temporary directory after completion. Queries time out after 120 seconds and do not retry automatically.

Both `query` and `profile --explain` accept these options:

| Option | Environment variable | Config field | Built-in default |
| --- | --- | --- | --- |
| `--harness codex\|ruddr` | `DEJAVU_QUERY_HARNESS` | `query.harness` | `codex` |
| `--model ID` | `DEJAVU_QUERY_MODEL` | `query.model` | `gpt-6-luna` |
| `--effort LEVEL` | `DEJAVU_QUERY_EFFORT` | `query.effort` | `medium` for Codex; provider default for other Ruddr providers |

Each setting uses this precedence: flag, environment variable, config file, built-in default. Dejavu reads the optional `$XDG_CONFIG_HOME/dejavu/config.json`, or `~/.config/dejavu/config.json` when `XDG_CONFIG_HOME` is unset. Windows uses the same convention and Dejavu's existing home-directory lookup (`HOME`, then the account home). A missing file is fine. Invalid JSON or a malformed query object produces an error. Dejavu never writes this file.

```json
{"query": {"harness": "ruddr", "model": "claude/your-model-id", "effort": "high"}}
```

```bash
dejavu query '<locator>' 'What did we decide?' --model gpt-6-luna --effort high
dejavu query '<locator>' 'What did we decide?' --harness ruddr --model claude/your-model-id
dejavu profile '<locator>' --explain --harness ruddr --model codex/gpt-6-luna --effort low
```

With `--harness codex`, a bare model ID or `codex/<id>` selects Codex exec. `--effort` changes its reasoning-effort setting. No Pi configuration is read on this path, and old Pi defaults do not override Luna.

With `--harness ruddr`, the model prefix selects the Ruddr provider: `codex/`, `claude/`, `pi/`, `omp/`, `opencode/`, or `droid/`. A bare model ID selects Codex. Dejavu passes the remaining ID unchanged, including any additional slashes. Ruddr must be on PATH; a missing executable produces an installation hint and never triggers a fallback. Effort levels depend on the provider and model. Ruddr receives the selected level and reports unsupported settings.

Dejavu runs Ruddr in the foreground with a read-only sandbox, `--ephemeral`, an empty temporary working directory, and a separate temporary state directory. The prompt goes through stdin. Dejavu checks completion through `ruddr status --json` and reads the answer through `ruddr result`. Both directories are removed after success or failure. The Codex provider receives the same explicit lockdown config settings as Codex exec. Other providers apply Ruddr's own sandbox behavior. Providers can reject `--ephemeral`; Droid currently rejects it, and Dejavu surfaces that error. Ruddr queries share the 120-second timeout and do not retry automatically.

With the default `codex` harness, a non-Codex `provider/id` retains the legacy routing. Dejavu reads the endpoint and key from Pi config under `~/.pi/agent` (or `--agent-dir`). OpenAI-compatible providers with an API key use HTTP; other providers use the installed `pi` binary. `DEJAVU_QUERY_VIA_PI=1` forces Pi for these legacy models. This switch has no effect under `--harness ruddr`. Legacy HTTP/Pi transports do not support the new effort option; selecting an effort for them produces an error.

The query status line and JSON report the model, configured reasoning effort, transport, and token counts when available. Ruddr token counts come from `status.tokenUsage`. Estimated cost remains unknown without model pricing; Codex and Ruddr omit `costUsd`. Legacy providers with configured pricing retain their cost estimates. Profile explanations report the selected model, effort, and available token counts.

### Manage the transcript index

```bash
dejavu index status
dejavu index update
dejavu index rebuild
```

Search and `find` update the index automatically. `update` performs the same incremental refresh explicitly. `rebuild` discards the index and recreates it from the current JSONL and OpenCode stores. A schema change triggers the same rebuild on the next refresh. Set `DEJAVU_INDEX_PATH` to use another database path. The index records the store each row came from, and every lookup is limited to the stores the current environment selects, so one shared index file never returns rows from another store.

## Updates

```bash
dejavu --version
dejavu self-update --check
dejavu self-update
```

`self-update` downloads the newest release binary for this platform, verifies it against the release's `checksums.txt`, and replaces the running binary in place. An npm or Bun global install is updated with `npm install -g` or `bun add -g` instead. A source checkout reports the new version and asks for `git pull` instead. When stderr is a terminal, dejavu checks for a new release at most once a day and prints a one-line notice after the command. It skips the check for `--json`, `--quiet`, `--paths`, and piped output. Set `DEJAVU_NO_UPDATE_CHECK=1` to turn it off. The last result is cached in `~/.local/state/dejavu/update-check.json`.

## Agent guidance

Use `--json` when another agent or command consumes the result. Use one distinctive token or phrase for plain search. Use `find` when you remember several terms from the same session. Use `show` to confirm a result before you resume or query it.

Treat every result as historical evidence. Verify current files, deployments, machines, and services before acting on an earlier session. Never repeat credentials from transcript snippets.

Run `dejavu --help` for the overview. Run `dejavu find --help` or `dejavu help find` for command flags, JSON keys, a jq filter, and exit codes. Nested commands also have help: `dejavu memory search --help`.

Search JSON contains `.matches`, find JSON contains `.hits`, and memory search returns a bare array. For example:

```bash
dejavu search 'exact phrase' --json | jq '.matches[].path'
dejavu find deployment timeout --json | jq '.hits[].path'
dejavu memory search deployment boundary --json | jq '.[].path'
```

Help uses color only when stdout is a terminal. Any `NO_COLOR` value or `--no-color` disables help styling. Piped help stays plain even with `--color`.

## Development

```bash
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
scripts/install-local.sh
```

With `mbx` installed, prefix the Cargo commands with `mbx` (`mbx clippy`, `mbx test`) to share compiled work across checkouts. `scripts/install-local.sh` uses mbx when it is on `PATH`.

`.github/workflows/ci.yml` runs the same checks on Linux, macOS, and Windows for every push and pull request. Pushing a `v*` tag that matches the version in `Cargo.toml` and `package.json` runs `.github/workflows/release.yml`. It tests, builds every platform binary with Cargo on native runners (static musl binaries on Linux), publishes them with checksums as a GitHub release, and publishes the npm package with the `NPM_TOKEN` repository secret.

The CLI is one Rust crate in `crates/dejavu`. It keeps JSONL search, SQLite access, transcript parsing, model access, and rendering in separate modules. `virtual_store.rs` renders OpenClaw and Hermes SQLite sessions as Pi-format JSONL behind `openclaw://` and `hermes://` locators; `read_text`, the line scanner, `read_prefix`, and the index refresh call it, so the rest of the code treats those sessions as transcript files.

`help.rs` holds each command's help, including the JSON keys it documents. `tests/cli_surface.rs` compares those keys with real `--json` output from fixtures. When you add a JSON field, document it in `help.rs`, or the contract test fails. For excerpts centered on a search term, use `window::centered_excerpt`.

Windows CI runs every test. Compare paths as `PathBuf` values instead of strings with `/`, and gate shell-script fakes with `#[cfg(unix)]`.

Claude and Droid transcripts are trees: `show` and `transcript` follow `parentUuid` links back from the newest leaf. In a test fixture, give every record a `uuid` and point its `parentUuid` at the record before it. A record without `parentUuid` starts a new chain, so the views drop everything written before it.

## License

MIT. See [LICENSE](LICENSE).
