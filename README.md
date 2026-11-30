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
| 🪙 **Token savings up to ~75%** | Aggressive per-request context trimming on long chats — without touching your stored history. |
| ⚡ **Fast by default** | `release-lite` profile, thin LTO, stripped binaries, no debug info, faster links. |
| 🧠 **Lower RAM** | Allocator tuning, periodic heap trim, and automatic wasm-memory reclamation. |
| 🔒 **Zero tracking** | No telemetry, no metrics, no auto-update, no hidden sign-in. |
| 🛂 **Supervisor mode** | Delegate subtasks to an external CLI agent (Antigravity `agy`) and MCP servers. |
| 📋 **Task log** | A durable `.agent/TODO.md` keeps long tasks on track across compactions. |

---

## Why it's cheap to run: up to ~75% fewer input tokens

Every model request is rebuilt from a set of **lossless, stored-history-preserving
passes** (`agent.token_savings`). On a long agent session these compound, and in
practice input tokens per request drop by **up to ~75%** compared to a stock Zed
chat replaying the same conversation.

What gets trimmed before sending to the model — while the full text stays visible
in the UI:

- **Tool-output caps** — a single huge result is truncated to its head and tail
  (`tool_output_token_limit`, default 30k).
- **Old-turn shrinking** — tool output in older turns is squeezed to a small
  budget (`old_tool_output_token_limit`, default 400 tokens).
- **Ephemeral tools** — terminal, grep, fetch, diagnostics and friends are
  dropped entirely after 2 turns (`ephemeral_tools`).
- **De-duplication** — repeated identical tool results are replaced with a
  placeholder.
- **Latest-read wins** — only the newest `read_file` output per path is kept.
- **Noise removal** — ANSI escapes stripped, old images replaced with a
  placeholder, old reasoning/thinking removed from history.
- **Old tool inputs** — the arguments of stale `write_file`/`edit_file` calls are
  emptied so large payloads are never replayed.

All of it is configurable, all of it is on by default, and none of it mutates
your saved conversation. Tune it under `agent.token_savings` in settings.

## Performance

Speed and efficiency are not an afterthought here:

- **`release-lite`** build profile with **thin LTO across 16 codegen units** —
  it compiles several times faster than a single-unit build and ships smaller
  binaries.
- **Stripped release builds**, and **no debug info in dev builds** (the single
  largest consumer of `target/` and a link-time drag).
- **Fast linking on Linux** with `lld`.
- **Startup does not decompress every saved chat** — thread maintenance reads a
  cached token estimate and only opens the chats that actually need shrinking.
- **Bounded highlight & journal caches** — per-buffer syntax-highlight caches are
  capped, and the profiler's ring buffer stays a fixed 1 MiB, so heaviness while
  editing does not translate into forever-growth.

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
an external CLI agent (defaults to Antigravity CLI `agy`) and/or connected MCP
servers. It then **verifies** the work: it inspects `changed_files` and
`git diff --stat`, reads the modified files, runs diagnostics and tests, and
accepts, fixes, or reverts the changes. Rate limits, quotas and auth failures are
handled with cooldowns and a graceful fallback to native tools instead of a
retry loop.

Configure it from the **Supervisor & External Delegation** settings page
(`agent.supervisor`) or the per-chat toolbar button.

## Long-running chats

- **Auto mode** answers routine tool-confirmation prompts automatically, so the
  agent keeps working instead of stopping for a click.
- **Message queue** that survives restarts.
- **Thread maintenance** prunes and shrinks saved chats by age, count, or token
  size, so a database grown over days stays bounded.
- **Task log** toggle keeps a running `.agent/TODO.md` (plan, key findings, file
  map) so long tasks keep their thread across compaction; `.agent/` is added to
  `.gitignore` automatically.
- **Token usage window** with per-row breakdowns (requests, cache hit %, saved
  tokens) and a hover tooltip per timeline bucket.

## Privacy: no tracking

Telemetry, metrics and auto-update are disabled. Sign-in is hidden, and the build
cannot replace itself with upstream Zed. Working data (databases, logs, caches)
lives in its own directory, so `my zed` and Zed can run side by side while
sharing settings, themes, keymaps and providers.

---

## Installation

Only the **three most recent** releases are kept on GitHub; older releases and
their tags are removed automatically. Grab the installer for your platform from
the [Releases](../../releases) page:

- **Windows** — `ZedEditorUserSetup-x64-*.exe`
- **Linux** — `zed-linux-*.tar.gz` (extract and run `bin/zed`)

The app installs as `my zed`, next to Zed.

## Building from source

Rust and the platform toolchain are required.

```sh
# Linux
./script/linux          # installs system dependencies
cargo build --profile release-lite -p zed

# Windows (PowerShell): install the Visual Studio C++ build tools, LLVM and
# Inno Setup, then:
cargo build --profile release-lite -p zed
```

Reproduce a release artifact locally:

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
