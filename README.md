<div align="center">

# my zed

**A fast, lean, token-frugal fork of [Zed](https://github.com/zed-industries/zed).**

Built for long agent sessions that stay cheap, keep their memory in check, and never phone home.

![based on upstream Zed 1.31.0](https://img.shields.io/badge/upstream-1.31.0-black)
![token savings up to ~75%](https://img.shields.io/badge/input%20tokens-up%20to%20~75%25%20less-2ea043)
![no telemetry](https://img.shields.io/badge/telemetry-none-2ea043)
![memory](https://img.shields.io/badge/RAM-trimmed%20back%20to%20the%20OS-blue)
![license](https://img.shields.io/badge/license-GPL--3.0--or--later-blue)

</div>

---

> [!WARNING]
> This is a **personal, unofficial build with no warranty of any kind**. It is
> not affiliated with or endorsed by the Zed team. Use it at your own risk —
> expect rough edges, breaking changes and data loss. Back up your work. No
> support, no SLA, no guarantees that it is fit for any purpose.

`my zed` is a personal, lightweight build of Zed based on upstream `1.31.0`. It
keeps everything that makes Zed fast, then adds a set of focused changes aimed at
one thing: **running heavy AI coding sessions for hours without the cost or the
memory footprint creeping up.**

## Highlights

| | |
| --- | --- |
| 🪙 **Token savings up to ~75%** | Lossless per-request context trimming, tool-output compression and a cache-stable history grid — without touching your stored history. |
| ⚡ **Fast by default** | Shipped `release` profile with thin LTO and stripped debug info; `release-lite` for fast local builds. |
| 🧠 **Lower RAM** | Allocator tuning, periodic heap trim, terminal scrollback byte caps, image-asset release and automatic wasm-memory reclamation. |
| 🗄️ **Storage management** | A Storage settings page reports disk usage and runs cleanup and database compaction on demand. |
| 🎙️ **Voice input** | Live local dictation with progress, stats, a model tester and in-memory recordings. |
| 🔒 **Zero tracking** | No telemetry, no metrics, no hidden sign-in; auto-updates fetch only this fork's releases. |
| 🛂 **Supervisor mode** | Delegate subtasks to an external CLI agent (Antigravity `agy`, fallbacks included) and MCP servers. |
| 📋 **Task log** | A durable `.agent/TODO.md` keeps long tasks on track across compactions. |

---

## Why it's cheap to run: up to ~75% fewer input tokens

Every model request is rebuilt from a set of **lossless, stored-history-preserving
passes** (`agent.token_savings`). On a long agent session these compound, and in
practice input tokens per request drop by **up to ~75%** compared to a stock Zed
chat replaying the same conversation.

What gets trimmed before sending to the model — while the full text stays visible
in the UI:

- **Compression at creation time** — tool output is compressed once when it is
  produced (`compress_tool_output`, on by default): `cargo test` noise, `git diff`
  index lines, repeated lines and error blocks, grep path grouping. Because it is
  applied before storage, the stored history stays byte-stable.
- **Tool-output caps** — a single huge result is truncated to its head and tail
  (`tool_output_token_limit`, default 30k, with per-tool overrides).
- **Old-turn shrinking** — tool output in older turns is squeezed to a small
  budget (`old_tool_output_token_limit`, default 400 tokens).
- **Ephemeral tools** — `terminal`, `grep`, `find_path`, `find_references`,
  `list_directory`, `fetch`, `web_search`, `diagnostics` and
  `list_agents_and_models` are dropped entirely after 2 turns (`ephemeral_tools`).
- **De-duplication** — repeated identical tool results are replaced with a
  placeholder.
- **Latest-read wins** — only the newest `read_file` output per path is kept.
- **Noise removal** — ANSI escapes stripped, old images replaced with a
  placeholder, old reasoning/thinking removed from history.
- **Old tool inputs** — the arguments of stale `write_file`/`edit_file` calls are
  emptied so large payloads are never replayed.
- **Cache-stable history grid** — history rewriting happens only every 32 tool
  turns (`history_rewrite_quantum_turns`, default 32). Between grid steps the
  request prefix is append-only, so providers that cache an unchanged prefix keep
  billing it at cache-read price. Providers with a smaller discount (4–6×) are
  better served by 8–16; it is a single setting.

Two companions keep long sessions cheap and sane: a **soft loop guard** turns
repeated identical tool calls into an error instead of re-running them, and a
per-chat **terse mode** toggle asks the model for shorter replies to cut output
tokens. Auto-compaction triggers at 90% of the context window by default
(`agent.auto_compact.threshold`), and the chat token budget in the footer is
editable (click it to enter any token count, or clear it for no limit).

All of it is configurable, all of it is on by default, and none of it mutates
your saved conversation. Tune it under `agent.token_savings` in settings.

## Performance

Speed and efficiency are not an afterthought here:

- **Shipped `release` profile** uses **thin LTO across 16 codegen units** and
  strips debug info, making release binaries smaller and links faster than a
  single-unit build.
- **`release-lite`** inherits `release` but turns LTO off and enables incremental
  compilation — several times faster to build locally when iterating.
- **`build-fast`** inherits `dev` with 32 codegen units for quick development;
  dev builds keep **no debug info** (the single largest consumer of `target/` and
  a link-time drag). Use the `dbg` profile when symbolicated backtraces are
  needed.
- **Fast linking on Linux** with `lld`; release bundles add safe identical-code
  folding (`--icf=safe`).
- **Local builds report the fork version** — `1.31.0-my.N`, or
  `1.31.0-my.N-<commits>-g<sha>` between tags — in About and `zed --version`.
- **Startup does not decompress every saved chat** — thread maintenance reads a
  cached token estimate and only opens the chats that actually need shrinking.
- **Bounded highlight & journal caches** — per-buffer syntax-highlight caches are
  capped (1 MiB for text, 2 MiB for chunks), and the profiler's ring buffer stays
  a fixed 1 MiB, so heaviness while editing does not translate into
  forever-growth.

## Lower memory

The default build uses the system allocator with memory-oriented tweaks that are
**on by default**:

- **Allocator tuning (Linux/glibc).** Large transient buffers (decoded images,
  rendering scratch space, diffs) are served by `mmap` and returned to the kernel
  as soon as they are freed instead of inflating the heap. Malloc arenas are
  capped at 2 so the heap cannot fragment into one empty arena per thread.
- **Periodic heap trim.** `resources.trim_interval_secs` (default `60`) asks the
  allocator to hand free pages back to the OS each cycle — changeable without a
  restart, `0` disables it.
- **Terminal scrollback by bytes, not lines.** Task and display-only terminals
  are capped at 32 MiB of retained scrollback, finished task terminals keep only
  a 512 KiB tail, and the limit is measured on the grids and re-applied during
  resize. User terminals keep their configured line limit. Agent output is
  captured separately with its own 256 KiB / 10,000-line limit, and terminal
  output that arrives before a terminal exists is buffered up to 256 KiB.
  Widening a terminal no longer evicts rows that fit, and one noisy build cannot
  retain hundreds of megabytes.
- **Image assets are released.** Thread-owned image assets are claimed and
  released so cached images are freed when a chat is truncated or dropped, and
  waiting views are notified when a pending asset is removed.
- **Wasm memory reclamation.** Extension linear memory only ever grows, so a
  background task transparently reloads any extension whose wasm memory crosses
  96 MB (and has grown ≥ 32 MB since last recycle), returning it to the process.
  Each is also capped at 512 MB so a misbehaving extension cannot run away.
- **On-demand browser.** The `browser` context server is not started when a
  project opens; enabling browser access starts it and disabling it tears down
  Playwright and its Chromium process tree.

Profiling notes: a fresh instance peaks around **~120 MB of heap**, and open
buffers (mostly tree-sitter trees) dominate after that. Closing tabs releases
them. If the log shows live heap climbing while retained heap stays near zero,
that is real, live allocation growth — trace it with a profiler rather than
expecting a trim; trimming only returns pages the program already released.

> Optional: build with `--features mimalloc` for an alternative allocator. It is
> not the default — measured on this fork it used more resident memory than glibc
> unless also tuned. See the [memory notes in git history](./CHANGELOG.md).

## Supervisor mode

When enabled (off by default), the native agent becomes a **supervisor** that can
delegate well-scoped subtasks — `investigate`, `fix`, `implement`, `review` — to
an external CLI agent (defaults to Antigravity CLI `agy`, with `opencode`,
`commandcode` and `cline` as fallbacks) and/or connected MCP servers. It then
**verifies** the work: it inspects `changed_files` and `git diff --stat`, reads
the modified files, runs diagnostics and tests, and accepts, fixes, or reverts
the changes. Rate limits, quotas and auth failures are handled with cooldowns
and a graceful fallback to native tools instead of a retry loop.

The in-chat model menu discovers models from the CLI itself (`--list-models`,
including Command Code's grouped output) and lists **pinned quick-pick models**
first — `claude` and `deepseek-v4.1-flash` by default, matched case-insensitively
as substrings of the model id. Add your own under Settings › Agent › Supervisor.
External delegation has a 300-second timeout and a 300-second rate-limit
cooldown; `auto_fallback` lets it fall back automatically, and MCP delegation
can be turned off with `allow_mcp_delegation`.

Configure it from the **Supervisor & External Delegation** settings page
(`agent.supervisor`) or the per-chat toolbar button.

## Long-running chats

- **Auto mode** answers routine tool-confirmation prompts automatically,
  including legacy Save/Discard, overwrite and sandbox-fallback choices, so the
  agent keeps working instead of stopping for a click. It also retries requests
  interrupted by transient provider errors (stream/connection, rate limits,
  overloads) with exponential backoff, and drains the message queue after turns
  and error/refusal/token-limit stops. A manual stop or turning Auto mode off
  still pauses the queue.
- **Message queue** that survives restarts and keeps queued messages from being
  cancelled while Auto mode drains them.
- **Storage management** — a **Storage settings page** reports disk usage for
  `threads.db` (file, WAL, SHM, SQLite page stats, thread count and largest
  thread token counts), local voice models, voice engines, prettier, logs, hang traces,
  crash reports, legacy voice recordings and update artifacts. From there you
  can **Compact DB** (switches SQLite to incremental auto-vacuum and reclaims
  space, reporting bytes freed) or **Run cleanup**. Automatic cleanup is off by
  default (`storage.auto_cleanup_enabled`); when enabled it runs every 6 hours
  and follows the `storage.*` categories (old hang traces and crash reports after
  14 days, rotated log trimmed to its last 2000 lines, legacy voice recordings and
  stale voice temp files, update artifacts older than an hour, migration
  backups).
- **Thread maintenance** prunes and shrinks saved chats by age, count, or token
  size, so a database grown over days stays bounded.
- **Task log** toggle keeps a running `.agent/TODO.md` (plan, key findings, file
  map) so long tasks keep their thread across compaction; `.agent/` is added to
  `.gitignore` automatically.
- **Voice input** — live transcription while you speak, followed by a final pass
  that replaces the provisional preview, with in-memory recordings by default
  (old builds' recordings are cleaned up). The microphone row shows recording
  and transcribing state with a Discard action; the microphone menu tracks audio
  dictated, wall time and realtime factor, and offers **Test Model** against
  bundled clips with speed and word-error rate. The default local engine is
  in-process TinyASR with the `tinyasr-en-ru-uk` model (Russian, English and
  Ukrainian, no whisper.cpp binary required); other language packs can be
  downloaded from Settings, with a dictation-language picker and automatic
  language detection. Optional transcript cleanup uses your inline assistant
  model. Settings live under `voice_input`.
- **Token usage window** with per-row breakdowns (requests, cache hit %, saved
  tokens), DeepSeek's `prompt_cache_hit_tokens`, a refresh button with an anomaly
  badge for suspicious cache-miss rows, project attribution to the primary
  folder, and summary cards that cover all rows rather than the visible page.

## Privacy: no tracking

Telemetry and metrics are disabled. Sign-in is hidden, and the build cannot
replace itself with upstream Zed: the built-in updater (`auto_update`, on by
default) only fetches `latest.json` and release artifacts from **this fork's**
GitHub releases, and can be turned off entirely in settings. Working data
(databases, logs, caches) lives in its own directory, so `my zed` and Zed can run
side by side while sharing settings, themes, keymaps and providers.

---

## Installation

Only the **three most recent** releases are kept on GitHub; older releases are
removed automatically (their git tags remain). Grab the installer for your
platform from the [Releases](../../releases) page:

- **Windows** — `ZedEditorUserSetup-x64-*.exe`
- **Linux** — `zed-linux-*.tar.gz` (extract and run `bin/zed`)

The app installs as `my zed`, next to Zed. On Linux the updater installs a new
version into the `.app` directory the running binary came from, so a fork placed
in `~/.local/my-zed.app` updates in place.

## Building from source

Rust and the platform toolchain are required.

```sh
# Linux
./script/linux          # installs system dependencies
cargo build --profile release-lite -p zed   # fast local build, no LTO
cargo build --profile build-fast -p zed     # dev build with 32 codegen units

# Windows (PowerShell): install the Visual Studio C++ build tools, LLVM and
# Inno Setup, then:
cargo build --profile release-lite -p zed
```

Shipped release binaries are built with the `release` profile (thin LTO,
stripped debug info), not `release-lite`. Reproduce a release artifact locally:

```sh
./script/bundle-linux                              # Linux tarball
./script/bundle-windows.ps1 -Architecture x86_64   # Windows installer
```

See [CHANGELOG.md](./CHANGELOG.md) for the full list of differences from upstream
Zed.

## Licensing

Zed's source code is licensed primarily under GPL-3.0-or-later, with Apache-2.0
components where marked. This fork keeps the same licensing.
See [LICENSE-GPL](./LICENSE-GPL), [LICENSE-APACHE](./LICENSE-APACHE) and
upstream's [licensing notes](https://github.com/zed-industries/zed#licensing).
