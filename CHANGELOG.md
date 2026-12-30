# my zed — Changelog

`my zed` is a personal, lightweight fork of [Zed](https://github.com/zed-industries/zed)
based on upstream Zed `1.31.0`. This file describes how the fork differs from
upstream Zed. It is not a chronological log: the fork ships as a single version.

## 1.31.0-my.60

### Agent

- Added a Storage settings page (Settings › Storage) that reports disk usage for
  the thread database (`threads.db` file, WAL and SHM, page count, freelist,
  threads stored and the largest thread's estimated tokens), application
  databases, voice models (with per-model sizes and a Delete model button), voice
  engines, Prettier, logs, hang traces, crash reports, legacy voice recordings
  and update artifacts, plus the total measured. It has Refresh, Compact DB and
  Run cleanup buttons.
- Compact DB switches the thread database to incremental auto-vacuum and runs a
  full `VACUUM` once when the mode changes, then uses `PRAGMA incremental_vacuum`
  on later runs. New databases open with incremental auto-vacuum enabled;
  existing ones only switch during an explicit compaction. Before/after
  statistics, reclaimed bytes and warnings are reported.
- Automatic cleanup is off by default. When `storage.auto_cleanup_enabled` is
  turned on it runs the selected categories once immediately and then repeats
  every `auto_cleanup_interval_hours` (default 6; `0` means once). All categories
  default to on: old migration backup copies, hang traces older than 14 days,
  crash reports older than 14 days, legacy `<data>/voice-recordings`, downloaded
  update archives and extraction folders older than an hour, rotated
  `Zed.log.old` trimmed to 2000 lines (the live log is untouched), and stale
  temporary WAV files from interrupted transcription. The fork's old
  `disk_cleanup` module was replaced by this shared implementation.
- Auto mode's queue drain no longer cancels in-flight work when dispatching a
  queued message. A message is only interrupted when a turn is actually
  generating or the thread reports background activity; otherwise automatic
  dispatch leaves pending submissions attached to the thread.
- The thread token limit is now enforced while a turn is already generating.
  Once usage reaches the limit, the active generation is cancelled and queued
  messages, auto-continue and automatic retries stay paused with the token limit
  notice shown.
- Command Code and OpenAI-compatible requests to Command Code now send a
  `commandcode-session-id` header derived from the thread id (or a stable
  SHA-256 fallback), so a conversation stays pinned to one prompt-cache shard.
  The header is injected for both OpenAI-compatible and Anthropic-compatible
  streaming requests.
- OpenAI-compatible provider settings now accept a literal `api_key` and an
  `api_key_env` override, which takes precedence over the default
  `{PROVIDER_ID}_API_KEY` lookup. Changing the key source discards the
  previously loaded key and reloads it.
- The supervisor now parses grouped `commandcode --list-models` output, skips
  vendor headings without separators, bounds discovery to 20 seconds, and
  refreshes the CLI model cache on the first render when it is empty. Pinned
  models that the CLI no longer lists stay selectable in the in-chat menu and
  can be added or removed in Settings › Agent › Supervisor, where they are
  marked as added manually.

### Memory

- Finished task and display-only terminals now shrink their retained scrollback
  to a 512 KiB tail, and the agent-facing output capture releases after the final
  output is cached while still exposing the full head and tail to
  `head_lines`/`tail_lines`. Headless subprocess handles and parse buffers are
  dropped when a task finishes, and terminal updates release output when a
  thread is removed.
- Terminal output that arrives before the terminal entity exists is bounded to
  256 KiB, keeping the newest complete lines.
- Chat images are claimed and released with the entries that reference them, so
  truncated history and dropped threads no longer keep image assets alive. The
  GPUI asset cache wakes views waiting on an asset that was removed, and the
  image viewer participates in the same claiming scheme.
- The highlight cache now holds weak grammar references so cached highlights do
  not keep grammars alive, the inline assistant no longer retains confirmed
  assist alternatives, and the text locator's backward edits stay at a bounded
  depth during repeated backspaces.

### Voice input

- TinyASR is now the default local speech-recognition engine and `tinyasr-en-ru-uk`
  the default model, covering Russian, English and Ukrainian. It runs in-process,
  so local dictation no longer needs the whisper.cpp binary, and the models are
  downloaded directly from Hugging Face. The settings page lists all 38 TinyASR
  language packs for download and adds a dictation-language picker; when the
  language is left on automatic, TinyASR detects it with its bundled language-ID
  model.
- Local whisper-server models are prewarmed when recording starts, moving model
  loading out of the first live chunk's latency. If the whisper-server request
  fails, transcription falls back to a one-shot `whisper-cli` run and surfaces
  the server's HTTP error when both fail.
- Live dictation falls back cleanly when streaming fails: after two consecutive
  failed live passes, live preview stops with an informational notice, backs
  off polling, and the recording is transcribed as one coherent final take when
  stopped. Dead air is only skipped when no speech is audible; short or quiet
  fragments remain pending instead of advancing the cursor, and an audible
  recording is still sent untrimmed if the final chunks come back empty.
- The recorder tracks the peak level, active device name and capture stream
  errors. The UI warns when no sound arrives from the selected device, reports
  when the microphone stream has stopped working (for example after a headset
  is unplugged), and shows a live input-level meter.
- WAV processing uses a digital-silence floor and a relative threshold based on
  the recording peak, normalizes the peak, and detects pauses relative to the
  recent average level so quiet speech is not dropped and cuts do not land
  inside words. Recognized line continuations that split a word are rejoined.

### Linux

- Zed now starts when a data directory (extensions, languages, debug adapters,
  external agents or prompts) is a symlink whose target is missing. The target
  directory is recreated instead of aborting startup with
  `entity already exists when creating directory`.
- Linux auto-updates now install into the `.app` directory the running binary
  came from, so a fork installed at `~/.local/my-zed.app` updates in place
  instead of being copied to `~/.local/my-/zed.app` and `~/.local/zed.app`.

## 1.31.0-my.58

### Agent

- Auto mode now also retries `ThreadError::Other` failures whose message
  indicates a transient connection problem (unable to connect, connection,
  network, timed out, timeout, `econn`, fetch failed, error sending request),
  alongside stream errors, rate limits and server overloads.

## 1.31.0-my.59

### Agent

- Auto mode no longer leaves queued messages stranded after a turn ends. They
  now drain after completed turns, error, refusal and token-limit stops,
  restored recovery or persisted queues, and while a prompt's contents are
  still loading when a failure arrives. Manual stops and Auto mode off still
  pause the queue.

## 1.31.0-my.57

### Agent

- Auto mode now automatically retries requests interrupted by transient provider
  errors (stream/connection errors, rate limits, and server overloads) with
  exponential backoff instead of stopping and waiting for a manual Retry. The
  retry state resets when a turn completes, the user sends a new message,
  cancels generation, dismisses the error, or turns Auto mode off.

## 1.31.0-my.56

### Agent

- Auto mode now automatically resolves legacy tool confirmation choices that
  previously stopped the agent awaiting confirmation, including Save/Discard
  prompts for unsaved files, overwrite confirmations, and sandbox fallback
  choices. For unsaved-file edits it saves the user's changes and continues,
  and the waiting-for-confirmation sound is no longer played when a request is
  auto-approved.

## 1.31.0-my.55

### Agent

- The chat token budget is now editable. Click the token-budget indicator in the
  chat footer to open a dialog and enter any token count (for example `500k`,
  `1.5m`, `10b`, with spaces, `_`, or `,` separators and Cyrillic `к`/`м`/`б`
  suffixes), raise it past the old 1M ceiling, or clear it for no limit. The old
  presets remain as one-click buttons. Inputs above `i64::MAX` are rejected so
  the value always round-trips through storage.
- The indicator shows tokens spent against the budget (`500.0k / 1.00M`, or
  `500.0k used` when unlimited), and the tooltip shows the amount already spent.
  Native chats are now checked against their cumulative token usage instead of
  the current context size, matching the budget's meaning, and the limit error
  points to the budget dialog rather than the token-usage tooltip.

## 1.31.0-my.54

### Agent

- ChatGPT Subscription model discovery no longer drops newer models such as
  GPT-6.3 Astra when the catalog request fails. Temporary Cloudflare 403
  responses, DNS errors, timeouts, 5xx and rate limits are retried with
  backoff, the last successful account catalog is cached on disk and used when
  refreshing fails, malformed entries no longer discard the whole response, and
  the built-in fallback includes the GPT-6.3, GPT-6.2 and GPT-6.1 families.

## 1.31.0-my.53

### Agent

- The in-chat supervisor model menu now lists starred models first, so a CLI
  that reports dozens of models no longer buries the ones you use. Models are
  starred in Settings › Agent › Supervisor under "Quick Pick Models" and match
  case-insensitively as substrings of the model id; the defaults are Claude and
  DeepSeek Flash. The currently active model always stays reachable, and
  unstarring one model no longer unstars its siblings when a broad pattern
  such as `claude` matched several.

## 1.31.0-my.51

### Memory

- Scrollback of build/agent terminals is now bounded by the bytes it actually
  retains, and the bound is applied to the grids instead of to the configured
  line count. Alacritty sizes every history row by the terminal's column count,
  so the hardcoded 100 000 lines that task and display-only terminals were
  given could retain hundreds of megabytes per terminal for as long as the
  terminal lived. A heap profile of a long-running session put terminal
  scrollback at the top of leaked bytes, ahead of syntax parsing.
- The trim works on rows as they leave the grid and measures those rows, so it
  applies to headless task terminals that are never drawn, keeps a widened
  window from inflating retained bytes, and trims only after a reflow to the new
  width. A resize no longer throws away output that would still fit, and
  narrowing a terminal lets later output fill the freed budget again.
- The output the agent sees is captured independently of the display bound: the
  rows the grid drops are recorded outside it, so `head_lines`/`tail_lines` still
  address the real first/last lines of a wide terminal instead of a truncated
  grid. The capture keeps at most 10 000 lines or 256 KiB; past that the agent
  gets the head, an explicit `…` marker and the surviving tail, with the
  truncation flag set, and the truncation note no longer claims to show the
  first N bytes when the output was elided in the middle.

## 1.31.0-my.49

### Agent

- Dictation no longer cuts speech on loudness inside a word. Live splitting
  compared a summed frame level against a per-sample threshold, so every frame
  looked loud and the take was always cut at a fixed offset mid-word; the live
  transcript is now assembled from real pauses, with a hard cut only after 20 s
  of unbroken speech.
- Dead air is no longer sent to the recognizer. A live chunk is trimmed to speech
  and dropped when it holds less than ~0.7 s of it, which stops the recognizer
  from inventing words ("Спасибо.", subtitle credits) out of silence.
- Non-speech tokens (music, noise, breathing) are suppressed for the local
  engines, both `whisper-server` and `whisper-cli`.
- An explicit `voice_input.language` is now always forwarded to the recognizer.
  Previously a value of `auto` was stripped before the request, so no language
  reached the server and an English-biased detection could turn Russian speech
  into English text; `auto` is passed through explicitly now.
- The default local model is now `whisper-base` instead of `whisper-small`, which
  measured slower and no more accurate on a CPU-only machine.

## 1.31.0-my.48

### Agent

- Voice input now transcribes while you speak instead of only after you stop, so
  the first words appear a few seconds into a dictation. The final pass
  reconciles with what was already inserted instead of waiting on the whole take.
- Dictation no longer gets lost. A take is tagged with a generation, so text
  from an old take cannot land in the composer after you cleared it or started
  another one (previously a slow transcription could pop up under the next
  message). Stopping, discarding, and sending all cancel the in-flight take.
- Local engines and the optional transcript cleanup now have timeouts. A model
  that is too slow for the machine reports an error with a retry action instead
  of hanging the take silently.
- The microphone status row now shows a clear recording badge (language, elapsed
  time, segment count), a transcribing progress counter, and a Discard action.
- The microphone menu shows session statistics: how much audio was dictated, how
  long transcription took, the realtime factor, and a warning when the selected
  model cannot keep up with real time on this machine.
- Added **Test Model** to the microphone menu: it transcribes two bundled short
  clips (Russian and English) and reports speed and word-error rate, so you can
  tell up front whether a model runs well on this device.
- The default local model is now `whisper-small` instead of
  `whisper-large-v3-turbo`, which measured at only ~2× realtime on a CPU-only
  machine (a one-minute take took ~33 s). Superseded by `whisper-base` in
  `my.49`.
- The token usage page now sums every row into the summary cards. Previously the
  totals were computed from the 200 rows that fit in the table, so totals for a
  chat or project were under-reported once there were more rows than that.

## 1.31.0-my.47

### Agent

- The bundled `Command Code` preset now declares `reasoning_effort_off: "off"`, so
  turning thinking off works there without editing settings. Verified against the
  live API: it accepts exactly `off|low|medium|high|xhigh|max`, rejects `none` and
  `minimal` with HTTP 400, and treats a missing field as "reasoning on".

## 1.31.0-my.46

### Agent

- `Off` in the reasoning-effort menu of an OpenAI-compatible endpoint now really
  turns reasoning off, also for endpoints that have no `none` level. Some
  gateways spell "thinking off" as an effort literal instead of accepting an
  omitted field (`Command Code` uses `off` and keeps thinking on without it), so
  a model can declare `reasoning_effort_off: "off"` in
  `language_models.openai_compatible`. Previously an explicit `Off` fell through
  to the model default and thinking stayed on, and the parameter was omitted
  entirely when the bulb was toggled off.

### Build

- A build made from a commit that is not exactly on a tag now still names the
  fork revision (nearest tag plus `-<commits>-g<sha>`), instead of falling back
  to the bare upstream `1.31.0`. This is what `script/bundle-linux` now bakes in
  and what the About window and `zed --version` display.

## 1.31.0-my.45

### Agent

- OpenCode Zen models that can turn reasoning off (a `toggle` in the catalog, such
  as `deepseek-v4.1-flash`) now show the thinking bulb in the message editor and
  respect it: with the bulb off the request carries `reasoning_effort: "none"`
  instead of silently thinking. Previously the catalog's `toggle` option was
  ignored, so these models could only reason — and `Off` never appeared anywhere
  because Zen advertises its effort levels explicitly (`low`…`max`, no `off`).

## 1.31.0-my.44

### Build

- `zed --version` of a build that was not produced by the release workflow or
  `script/bundle-linux` (a plain `cargo build`/`cargo run`) now reports the fork
  tag too, instead of an empty version. my.43 covered the About window this way;
  the CLI now derives the same value from `git describe`.

## 1.31.0-my.43

### Build

- The version shown by `About my zed`, `zed --version` and `zed --system-specs`
  now includes the fork tag (`1.31.0-my.43`) for local builds too. Previously only
  the release workflow knew the tag, so a binary built from source reported a
  bare `1.31.0` and there was no way to tell which fork revision it was.

## 1.31.0-my.42

### Agent

- The reasoning-effort menu of an OpenAI-compatible endpoint no longer offers
  `Minimal`, which most gateways reject (`Command Code` accepts
  `off|low|medium|high|xhigh|max`), and offers `Off` instead. A request that
  carries an effort the endpoint does not accept (for example `minimal`
  persisted in an older thread) now falls back to the model default instead of
  failing the whole turn with `Invalid reasoning_effort`.

## 1.31.0-my.41

### Agent

- Tool-output compression is on by default (`agent.token_savings.compress_tool_output`).
  It only ever removes noise the model does not need, and console output from a
  shell that repeats the same failure dozens of times no longer pays for every
  copy.
- Terminal compression now collapses repeated multi-line blocks, not just runs
  of identical lines. A command that prints the same five-line error on every
  retry is stored once, followed by `[repeated xN]`.

## 1.31.0-my.40

### Agent

- Token Usage no longer inflates with the number of open project folders. A
  thread stores every folder its workspace had open, and the project breakdown
  attributed the full usage to each of them, so the same requests appeared
  under two or three projects and the page total looked like double billing.
  A thread is now attributed to its primary folder only.

### Voice input

- Microphone selection no longer prefers ALSA's `default` PCM on PipeWire.
  PipeWire wires that PCM to the default *sink* while still advertising it as an
  input, so recording from it captured the monitor of the system output (pure
  silence), and a persisted `alsa:default` selection pinned dictation to it.
  Candidates are ranked by name, output-like and null devices come last, and an
  explicitly selected output device no longer beats the ranked order.
- A take that contains only digital silence now reports which device produced
  it instead of handing silence to the transcription engine, which used to fail
  with a misleading model or audio error.
- Unpacked speech engines ship both `whisper-cli` and the legacy `main` wrapper,
  which only prints a deprecation notice. The executable search returned
  whichever file `read_dir` listed first, so transcription could run the wrapper
  and fail. Names are now matched in priority order.

## 1.31.0-my.39

### Agent

- Widened the history-rewrite grid to 32 tool turns (from 8) and made it a
  setting, `agent.token_savings.history_rewrite_quantum_turns`. DeepSeek-class
  providers bill cache reads at a 50x discount, so one prefix rewrite only pays
  for itself after ~50 cached turns; rewriting every 8 turns cost more than the
  history it saved. Models with a 4-6x cache discount can lower the grid again.
- Added optional `agent.token_savings.compress_tool_output` (off by default). It
  compresses a tool result once, before it is appended to the history: passing
  `cargo test` lines and git-diff bookkeeping are dropped, `grep` matches are
  grouped by file and very long `find_path` listings are capped. Because the
  rewrite happens at creation time, history stays append-only and the cache
  prefix stays byte-stable; code, diffs and tool arguments are never touched.
- Derive a stable per-conversation id and send it as `x-opencode-session` (plus
  a `my-zed` user agent) to OpenCode-compatible endpoints, which route one
  conversation to one cache shard by that header.
- Token Usage page: added a refresh button and an anomaly badge for rows that
  spend a lot of prompt tokens with almost no cache reads, so a broken cache is
  visible without digging into a chart.

### Build

- The updater treats a missing release manifest as "nothing to update to"
  instead of surfacing "Failed to Update".
- Linux releases publish their manifest immediately; the Windows asset is
  appended later, and a cancelled Windows build no longer blocks the release.

## 1.31.0-my.38

### Agent

- Fixed a remaining prompt-cache leak at the start of every conversation. The
  quantized eviction boundary from `my.37` clamped to zero while a thread had
  fewer tool turns than the grid step, so the *newest* tool result was still
  rewritten on every request. That rewrote the tail of the prefix each turn and
  produced cache misses for the first several turns of a session. The eviction
  helpers now return "keep everything" below one full grid step, so short
  histories are byte-stable and only start being trimmed once they reach the
  grid.
- Added a short-history regression test next to the existing prefix-stability
  test, so a boundary that slides again in the first turns is caught.

## 1.31.0-my.37

### Agent

- Made the conversation **append-only across requests**, which restores prompt
  caching for providers that only reuse an unchanged prefix (DeepSeek and
  `openai_compatible` endpoints like Command Code). Measured on the live endpoint:
  appending a message keeps ~98 % of the input cache, while editing a message in
  the middle drops it to 0 %. The token-savings passes used to move their
  eviction boundary by one turn on every step, rewriting history mid-conversation
  and forcing a full-price re-read of the whole prompt each time. All passes now
  snap to one shared grid of tool turns, so history is rewritten rarely and the
  prefix stays stable in between.

## 1.31.0-my.36

### Agent

- Made the default token-savings pass more conservative so it never forces the
  model to re-read what it just looked at: `terminal`, `grep`, `diagnostics`,
  `search_web` and `list_directory` results are no longer dropped as
  "ephemeral", and old tool-call inputs are kept for more turns. Dropping those
  results made the model repeat the same commands, which cost far more tokens
  than the history it saved.

### Build

- Clarified the `resources.log_file_size_limit_mb` setting: `0` keeps the small
  built-in cap (about 2 000 lines per log file), and larger values are clamped
  to that as a sane upper bound instead of letting logs grow to gigabytes.

## 1.31.0-my.34

### Agent

- Made the agent conversation prefix **stable for prompt caching**. The
  `keep_latest_read_per_path` savings pass used to rewrite older read results
  every time a file was read again, which changed the conversation prefix and
  invalidated the provider's prompt cache on the next request. Older reads are
  now left untouched and only trimmed by the normal token budget, so repeated
  file reads no longer cause the whole history to be re-billed at full price.
- Added a **soft loop guard** for repeated tool calls. When the model issues the
  same call with the same arguments and gets the same result several times in a
  row, the repeat is answered with a tool error explaining that the result is
  already in context, instead of running it again or cancelling the turn. A
  warning is logged first; calls whose output changes (polling) are never
  affected.
- Added tiny **loop-guard counters** to the local usage database (one row per
  day, not per event), so the effect of the guard can be reviewed later without
  growing the database or writing logs.
- Fixed **cache-read accounting** for DeepSeek-compatible providers. Their
  responses report cache hits in `prompt_cache_hit_tokens` rather than in
  `prompt_tokens_details.cached_tokens`, so the Token Usage page showed 0%
  cache read for those providers even when most of the prompt was cached.

## 1.31.0-my.27

### Agent

- Fixed the Token Usage page over-reporting **saved tokens** (for example
  5.8B saved against 732M actually sent). The saved-token estimate was
  recomputed over the whole history on every tool-call step and then summed,
  so the same trimmed content was counted again and again. It is now accounted
  marginally — each trimmed chunk is counted once — so the total stays bounded
  by the real size of the trimmed history.

### UI

- Fixed the About window on Windows clipping its bottom buttons: the fixed
  client height left no room once the native titlebar was accounted for, so
  Windows now reserves extra height.

## 1.31.0-my.25

### Agent

- Added **Supervisor Mode** (off by default): a per-chat toolbar button and
  menu in the agent composer, plus a dedicated **Supervisor & External
  Delegation** settings page (`agent.supervisor`). When enabled, the native
  agent acts as a supervisor that can delegate subtasks (`investigate`, `fix`,
  `implement`, `review`) to an external CLI agent (defaulting to Antigravity
  CLI `agy`) and/or connected MCP servers, inspect `changed_files` and
  `git diff --stat` before accepting work, and respect rate-limit cooldowns
  with automatic fallback to native tools.
- Fixed the Token Usage page (`token_usage_page.rs`): hovering over timeline
  buckets now shows a detailed tooltip (timestamp, total, input, output, cache
  read/write, saved tokens, requests), and the Providers breakdown merges
  case-insensitive duplicates (such as `OpenCode` and `opencode`).
- Expanded `token_savings.ephemeral_tools` in `default.json` with
  `find_references`, `web_search`, and `list_agents_and_models` so transient
  lookup results are dropped after 2 turns without affecting recent context or
  prompt caching.

### Build

- Linux release builds in `.github/workflows/release.yml` now link with `lld`
  (`clang` + `-fuse-ld=lld`) and set `CARGO_INCREMENTAL=0` to speed up linking
  and reduce CI disk/memory usage.

## 1.31.0-my.24

### Agent

- Chats have an optional token limit. It is offered from the composer next to
  the context indicator (25k / 50k / 100k / 200k), defaults to off, is saved
  with the thread and is cleared from the same menu. Requests that would exceed
  the limit are refused locally instead of being sent to the provider.

### Build

- Added `script/prune-target`, which reclaims space from `target/` without
  deleting the dependency builds that keep incremental compiles fast.

## 1.31.0-my.23

### Build

- Fixed the release workflow, which failed to start a build after being routed
  through a `main` run. Release tags build directly again.

## 1.31.0-my.21

### Build

- Development builds no longer emit debug info. It was the single largest
  consumer of disk in `target/` and slowed every link noticeably. Use
  `cargo build --profile dbg` when symbols are needed.
- Release builds are stripped and use thin LTO across 16 codegen units, which
  builds several times faster than a single unit. Shipped binaries are also
  smaller.
- A newly started release now cancels older in-flight release runs instead of
  competing with them for disk and runners.

## 1.31.0-my.20

### Agent

- Token usage statistics now attribute rows to the provider **id** instead of
  its display name. Custom OpenAI-compatible providers that share a name (for
  example `commandcode` and `opencode`) are now separate rows in the usage page
  instead of being merged into one. Older rows keep their recorded value and
  remain readable.

## 1.31.0-my.19

### Agent

- The token usage page shows per-row details on hover: request counts, cache
  hit percentage and saved tokens, so a large row can be inspected without
  opening another view.

## 1.31.0-my.18

### Performance

- Startup no longer decompresses every saved chat from every project. Thread
  maintenance now reads a cached token estimate stored alongside the thread
  metadata (covered by the listing index) and only opens the message blobs for
  chats that actually need shrinking. Chats saved by older builds are estimated
  lazily on their next save.

## 1.31.0-my.17

### Agent

- Token usage statistics now distinguish custom providers, and saved tokens are
  tracked end to end and shown in the stats page.
- Per-chat token limits are persisted with the thread metadata.
- The stats window stays usable when it contains rows recorded before the
  provider and thread columns existed.

## 1.31.0-my.16

### Agent

- Added a native token usage tab with per-chat, per-project, per-model and
  per-provider breakdowns and a clear button.
- The context indicator now uses the auto-compact budget as its denominator and
  turns red once it is exceeded.
- Improved token-savings defaults and recorded auxiliary requests (compaction
  and title generation) so they show up in statistics.
- Fixed an auto-continue double dispatch and removed per-chunk usage double
  counting.

## 1.31.0-my.15

### Agent

- Token-savings accounting now reflects the real request payload: tool-call
  arguments and compaction summaries are counted, so the request budget and
  reported saved tokens no longer ignore the largest bytes actually sent
  (write/edit payloads). Reporting uses ~4 bytes per token while truncation
  budgets stay conservative at 3 bytes per token.

## 1.31.0-my.14

### Agent

- Reading a file no longer leaks memory for the rest of the session. The action
  log used to keep every file the agent read alive — the buffer, its language
  server registration and a full syntax-highlighted diff of the whole file —
  even though files that were never edited never appear in the review pane.
  Files are now tracked for review only when the agent actually edits them, so
  long multi-hour sessions with hundreds of reads no longer accumulate gigabytes
  of retained buffers and parse trees.

## 1.31.0-my.13

### Agent

- Token usage statistics no longer undercount multi-step turns. Every model
  request in a turn is now recorded as its own usage row, so the statistics page
  sums all tool-call steps instead of collapsing the turn to a single step's
  tokens. Rows recorded before this build stay undercounted; honest totals begin
  with the first turn after installing it.
- A queued message is now sent when a turn ends normally even if the queue had
  been left paused by an earlier error or stop, instead of waiting for the user
  to send a new message to re-arm it. Manual stops and errors still keep the
  queue paused, and a stale pause no longer blocks later clean turns.

## 1.31.0-my.12

### Voice input

- Dictation works out of the box on a fresh install: the local engine is the
  default, and the first press of the microphone downloads the `whisper.cpp`
  binary (with progress in the composer and in settings) in addition to the
  model. Recording starts as soon as both are in place.
- The cloud engine defaults to Groq's `whisper-large-v3-turbo` instead of
  OpenRouter, which has no `/audio/transcriptions` endpoint and could never
  transcribe. The OpenRouter preset and the provider-routing logic that only it
  used were removed; Groq, OpenAI and a custom endpoint remain.
- The status line for dictation moved inside the composer, above the editor. It
  no longer floats over the bottom of the window, can always be dismissed, and
  clears itself when a dictation succeeds.
- Chunk merging was reworked: punctuation-only tokens no longer shift the
  overlap offset, a chunk that continues the previous one is rejoined without a
  duplicate word, a new sentence across a chunk boundary is capitalised while
  identifiers and function calls are left alone, and known Whisper
  hallucinations ("Thanks for watching", "Продолжение следует", subtitle
  credits) and non-speech annotations (`[BLANK_AUDIO]`, `(music)`, `♪`) are
  dropped instead of inserted.
- Leading and trailing silence is trimmed before transcription and a recording
  that contains no audio above the silence threshold is reported as "nothing to
  transcribe" instead of being sent to the model, which used to produce
  invented credits on silent microphone input.
- `whisper.cpp` is now invoked with previous-text conditioning disabled, so a
  noisy take no longer degenerates into repeated sentences.
- Windows: the managed `whisper.cpp` download now builds again. The command that
  starts it without flashing a console window needs `async-process`'s
  `CommandExt`, not `std`'s, which broke the Windows release build.

### Agent

- Context compaction and thread summaries no longer use a pinned "Command Code
  Compact" provider. Both were pointing at a separate provider entry even though
  they used the same model, so `/compact` went through a provider unrelated to the
  one the panel was using (and needed its own credentials). With the overrides
  removed they fall back to the default model, as upstream does.

## 1.31.0-my.9

### Voice input

- New microphone picker in `Settings → AI → Voice Input`. Every input device the
  system reports is listed with the system default first, and picking one pins
  it in `voice_input.device` without editing JSON. The page also names the
  device dictation will use when the setting is empty.
- If a microphone advertises a stream configuration it then refuses to start
  (a common PipeWire/ALSA node mismatch), the remaining configurations it
  supports are tried before falling back to another device.

## 1.31.0-my.8

### Voice input

- Starting a recording now tries every available microphone before giving up:
  the device from `voice_input.device`, then the call device from `audio`
  settings, the system default, and finally any enumerable input device. A
  disconnected or busy headset no longer blocks dictation, and the error names
  the microphones that were tried.

## 1.31.0-my.7

### Voice input UX

- The microphone button now starts and stops recording directly; a separate
  chevron next to it opens the dictation menu. The button sits in the left
  toolbar cluster, away from Send.
- New `Settings → AI → Voice Input` page: enable switch, engine choice, cloud
  provider overview, and a model manager that lists every local model with its
  size, description, live download progress, and Download / Cancel / Delete /
  Use buttons. `#voice_input` in the settings search now opens this page.
- Local model downloads are owned by the app instead of a menu: they keep
  running when the menu closes, show a progress bar in settings, and can be
  cancelled or deleted from disk.
- Dictation notices are dismissable and no longer linger at the bottom of the
  window; download errors are reported where the download started.

### Voice input

- Dictate prompts into the agent panel with the microphone button. Start and
  stop with the button or `ctrl-alt-m`, and the transcript is inserted into the
  message editor. Long dictations are split into chunks that are transcribed
  in order, so a failed request never discards what you already said, and the
  audio is kept on disk for retrying.
- Dictation is configured entirely through the new `voice_input` settings
  section: engine (`cloud` or `local`), language, input device, chunk length,
  silence auto-stop, insertion behaviour (`trailing_space`, `auto_submit`,
  `streaming`) and audio retention.
- The `cloud` engine talks to any OpenAI-compatible transcription API. The
  default preset is OpenRouter's `whisper-large-v3-turbo`, which routes to the
  cheapest serving provider automatically; a specific provider can be pinned
  with `voice_input.cloud.provider_slug`. Presets for Groq, OpenAI and a custom
  endpoint are included, and every request parameter is overridable.
- The `local` engine runs downloaded models on-device with `whisper.cpp` or
  `sherpa-onnx` (Whisper and Parakeet models, including the int8 Parakeet
  variants). Models are downloaded from the microphone menu, with progress, into
  the app data directory or a directory chosen in settings.
- Long dictations are split into bounded chunks (default 120s) that are
  transcribed and inserted incrementally, so a slow or failing request cannot
  interrupt the rest of the recording. The tail of the transcript is sent as a
  prompt to keep terminology and flow coherent across chunk boundaries, with the
  context size controlled by `voice_input.context_chars`.
- Spoken audio is never lost on failure: the untranscribed remainder is kept in
  memory and saved under `<data dir>/voice-recordings`, and "Retry Last
  Dictation" in the microphone menu resumes from where it stopped.

## 1.31.0-my.5

### Fixed

- Windows installers are attached to their GitHub release again. The
  `publish-windows` and prune jobs no longer rely on a repository checkout to
  resolve the repository, so `gh release upload` works; earlier tagged builds
  published the Linux asset but silently failed to attach `my-zed-x86_64.exe`.
  No application code changed compared to `1.31.0-my.4`.

## 1.31.0-my.4

### Windows Explorer integration

- The installer now registers its own file associations, ProgIDs, context-menu
  keys and COM class instead of reusing the identifiers of upstream Zed. Before
  this, installing my zed could take over the "Open with Zed" Explorer entry
  and file-type associations owned by a regular Zed install, and the right-click
  entry could show the wrong title.

## 1.31.0-my.3

### Windows release build fixes

- Tag-triggered releases are now built on the `stable` channel, so the Windows
  installer reports itself as `my zed` (not `my zed Dev`) and behaves like a
  release build. Previously every tagged build hardcoded `dev`.
- On Windows the app now stores its data in `%LOCALAPPDATA%\my-zed` instead of
  `%LOCALAPPDATA%\Zed`, so it no longer shares databases and chats with a
  regular Zed install. Settings, keymaps and themes still live in the shared
  `%APPDATA%\Zed` config directory, and API keys are read from the Windows
  Credential Manager that regular Zed already populated, so both carry over
  without any extra steps.
- "Import from Zed" now works on Windows: it imports chats, workspace state and
  assets from `%LOCALAPPDATA%\Zed` into the fork's own data directory.

### Smaller downloads and faster builds

- Linux releases no longer build or bundle the musl `remote-server` binary, so
  the Linux build is faster and the download smaller. Self-hosted remote
  servers can be fetched separately when needed.

## 1.31.0-my.2

### Memory fixes

- The built-in browser block no longer launches `npx @playwright/mcp` and a
  headless Chromium for every project that opens. It now starts only when a
  chat actually asks for browser access, which removes that whole process tree
  (a large share of the app's resident memory) from the baseline footprint.
- Extension WebAssembly linear memory is now bounded per extension (512 MiB
  hard cap) and periodically reclaimed. Memory that a wasm linear memory has
  grown into is never returned to the OS on its own, so any extension that had
  grown past 96 MiB is now recycled at most every 30 minutes, giving its pages
  back instead of letting the footprint creep up until a restart.

## 1.31.0-my.1

### Highlights

- Personal, self-contained build that installs alongside Zed and never
  self-updates to upstream.
- Aggressive, configurable token saving for agent requests.
- No telemetry, no metrics, no mandatory cloud account.
- Per-chat Auto mode, persisted message queue, resource monitor, token usage
  statistics, and a per-chat task log.

### Agent and token savings

- `agent.tool_output_token_limit` caps a single tool result before it reaches
  the model, so one noisy command cannot flood the context.
- `agent.token_savings` applies per-request context trimming on top of
  auto-compaction instead of replacing it. Every pass is an independent toggle:
  `keep_recent_turns`, `old_tool_output_token_limit`, `strip_ansi`,
  `dedupe_repeated_tool_results`, `drop_old_images`, `strip_old_thinking`,
  `strip_old_thinking_turns`, `total_request_token_budget`, `ephemeral_tools`.
- `strip_old_thinking_turns` removes reasoning only from turns older than the
  threshold, so recent thinking is preserved.
- A turn no longer stops silently when the model returns a completion with only
  reasoning and neither text nor a tool call. Such an empty response resumes
  the turn instead of ending it without doing anything.
- Token usage statistics window (`agent: Open Token Usage Stats`): input,
  output, cache read/write, total and estimated saved tokens, plus a
  per-bucket bar chart over selectable ranges. `Total` counts every processed
  token, cache hits included, so it lines up with provider dashboards instead
  of under-reporting. Usage is stored as one compact row per request in an
  append-only table and pruned after 90 days.

### Long-running chats

- `agent.thread_maintenance` prunes stored chats by age and count, and shrinks
  oversized chats by replacing old turns with a summary while keeping the most
  recent messages intact. All limits are settings.

### Chat UX

- Per-turn stats under the response: duration, token count and completion time.
- Message queue shows positions and highlights the next message to be sent,
  with controls to reorder entries.
- The queue is persisted and survives a crash or restart; a restored queue
  starts paused.
- Auto mode is per chat, persisted, marked in the chat list, and hidden for
  subagent views. While Auto mode is on, routine tool permission prompts (the
  settings-driven "confirm" kind) are resolved as "allow once" instead of
  waiting for a click; disabled tools and explicit deny rules are still
  enforced, and prompts that require choosing between actions (for example run
  sandboxed vs. unsandboxed) still ask.
- Per-chat **Task Log** toggle (checklist button next to the composer). When
  on, the agent maintains a running `.agent/TODO.md` in the project root with
  its plan, key findings and a short file map, written in English and kept to
  roughly 1000 lines so it stays a compact summary rather than a growing log.
  It is re-read at the start of each request, which lets long conversations
  survive context compaction without re-exploring the codebase. Enabling the
  toggle also adds `.agent/` to each open worktree's `.gitignore`.
- Per-chat **browser access** toggle (globe button next to the composer) grants
  the agent the built-in browser tools. The Playwright-driven Chromium is an
  isolated, in-memory browser, and the `browser` server is **on demand**: it is
  not started when a project opens, so no Playwright or Chromium process exists
  until a chat turns browser access on. Its lifetime is bound to the toggle:
  turning browser access off shuts the browser server down (freeing its memory)
  instead of leaving a headless Chromium running until the app exits.

### Resources and telemetry

- The `resources` block is fully configurable (sample interval, history length,
  status bar visibility, log size limit, and `trim_interval_secs`, which
  periodically returns unused heap pages to the OS via `malloc_trim`). The
  status bar shows CPU load with a mini-graph and current memory use.
- The status-bar memory number is the **resident memory of the whole process
  tree**, not just the editor process: it adds up every child the app spawns,
  including language servers and the Playwright-driven Chromium behind the
  browser tools. A large reading can therefore be mostly a child process rather
  than the editor itself. The `memory usage` log line reports the editor
  process alone (resident, live heap, retained heap, `mmap`).
- Memory no longer ratchets upward across a long session. On Linux/glibc the
  process raises `M_MMAP_THRESHOLD`/`M_TRIM_THRESHOLD` at startup so large
  transient buffers are returned to the OS when freed instead of inflating the
  heap, and `resources.trim_interval_secs` now defaults to `60` instead of `0`.
  The hourly `memory usage` log line also reports live heap, retained (free)
  heap, and `mmap` totals so growth can be told apart from fragmentation. Note
  that trimming only returns already-free pages; it does not (and cannot)
  shrink live allocations.
- The number of glibc malloc arenas is now capped at 2 in the binary itself
  (overridable with `MALLOC_ARENA_MAX`) rather than only via the launcher's
  environment, so the heap cannot fragment into one largely-empty arena per
  worker thread when the app is started by other means.
- The built-in `browser` context server is on demand rather than eager: it is
  not spawned at project open, so the baseline process tree no longer includes
  Playwright and a headless Chromium until browser access is actually enabled in
  a chat. This also keeps the browser server out of test and headless projects,
  which previously started `npx @playwright/mcp` on every project.
- `heaptrack` profiling of this fork is documented in the README's Memory
  section: the editor is ~120 MB of heap at idle, open buffers add ~2–3 MB of
  tree-sitter parse trees each, and long sessions used to grow through wasm
  linear memory (extensions) that only a restart reclaimed.
- Wasm linear memory is now reclaimed automatically instead of only on restart.
  Each wasm extension's linear memory is tracked by a `ResourceLimiter` and
  capped at 512 MB, and a background task reloads any extension whose linear
  memory crosses 96 MB (growing at least 32 MB since its last recycle), handing
  the old pages back to the process. The browser context server is also
  on-demand now, so no Playwright or Chromium process runs until a chat turns
  browser access on.
- Microsoft's mimalloc is available as an opt-in Cargo feature (`--features
  mimalloc`). It is not enabled by default because, measured on this fork, it
  used more resident memory than glibc unless also tuned with
  `MIMALLOC_ARENA_EAGER_COMMIT=0 MIMALLOC_PURGE_DELAY=0`. See the README for the
  numbers.
- Telemetry, metrics and auto-update are disabled by default. Auto-update is
  disabled at build level, so the fork cannot silently replace itself with
  upstream Zed. Sign-in, the user menu and the avatar are hidden.

### Naming and installation

- The app is renamed to `my zed` with its own app id, name, menu, About dialog
  and launcher, and installs alongside Zed without interfering with it.
- Existing settings are picked up automatically (config, themes, keymaps,
  providers and API keys from the system keyring). Extensions and language
  servers are reused through symlinks; only working data is kept separate.

### Build

- `release-lite` profile (no LTO or debug info) for fast, low-memory local
  builds, and a `build-fast` profile for iterating on the UI.
- The about/version string includes a short commit hash so local builds are
  easy to tell apart.

[1.31.0-my.1]: https://github.com/Envel-Nikita-Gutsenkov/my-zed/releases/tag/v1.31.0-my.1
