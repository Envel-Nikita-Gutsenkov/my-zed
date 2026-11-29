# Task

Goal, in the user's requested order:

1. Record everything below (done: this file).
2. Finish the previous tasks (stats/token work; see "Previous tasks").
3. Build + install a working my-zed build for the user.
4. Then work through the new research/feature requests below.

Repo: `Envel-Nikita-Gutsenkov/my-zed` (fork of Zed) at `/home/nikita/zed-src`.
Reply to the user in Russian.

# Plan

## Previous tasks (finish first)
- [x] `saved_tokens` written by `record_token_usage`, read by breakdown/totals, shown in UI.
- [x] Stats provider attribution: `TokenUsageEvent.provider` now stores provider **id** (`provider_id().0`) so custom providers (`commandcode`, `opencode`, ...) are distinguishable; UI falls back to raw id.
- [ ] Handle 6598 legacy rows with empty `provider`/`thread_id` (group as "(unknown)" gracefully or document as unfixable).
- [ ] Context indicator denominator: use auto-compact budget (100k) rather than raw window.
- [ ] Per-conversation token limit (default OFF): persist `Option<TokenLimit { max_tokens, period }>` in `ThreadMetadata`, UI chevron/popover next to `TokenUsageTooltip` in `render_token_usage`, per-thread usage query, enforce on send + stop in-flight turn on exceed, warning banner.
- [x] `cargo check -p agent -p agent_ui` passes.
- [x] Committed + pushed; tags `my.18` (startup fix), `my.19` (hover rows), `my.20` (provider id) released.
- [x] Installed `v1.31.0-my.20` into `~/.local/my-zed.app` (`zed --version` verified).
- [x] Deleted broken `my.21`/`my.22` releases+tags (I had made releases stop triggering on tags; restored in `my.23`).
- [ ] Wait for `my.23` (build/disk commit + restored tag-triggered release) and install over `.20`.

## New requests (after install)

### 1. Build time + disk (TOP PRIORITY)
- [ ] Measure `target/` size, per-crate breakdown; `cargo build --timings`.
- [ ] Try `sccache` (shared cache), `mold`/`lld` linker (`-fuse-ld`), `RUSTFLAGS="-C link-arg=-fuse-ld=mold"`.
- [ ] Split profiles: dev `debug = 1` or `0`, `debug = "line-tables-only"`; `incremental = false` trade-offs; `codegen-units`; `strip` release; `split-debuginfo`.
- [ ] Separate `target-dir` options: tmpfs (RAM-backed) for speed vs disk wear; document trade-offs (14 GB RAM limit).
- [ ] Prune: `cargo sweep`, `cargo-cache`; delete stale `target/` artifacts; ignore/minimize `target/` growth.
- [ ] Feature-gate heavy deps (`collab`, `livekit`, `webrtc`, `aws-*`, `wasmtime`, language grammars, `remote_server`) so dev builds skip them.
- [ ] Add a `script/` helper for a lean dev build (no default heavy features, mold, sccache).
- [ ] Deliver: concrete before/after numbers (time + GB).

### 2. Optional feature toggles
- [ ] Settings switches to disable features a normal dev doesn't need (collaboration/team, livekit calls, screen sharing, some extensions) to cut RAM/GPU/FD usage.
- [ ] Enable sensible defaults on this device.

### 3. Memory hygiene
- [x] CONFIRMED BUG: startup maintenance decompressed **every** thread of **every** project (`run_maintenance` -> `list_threads` reads `data` blob). This is the "all chats of all projects loaded at start" hole the user suspected.
  Fixed: `estimated_tokens` cached column + `threads_list_metadata_v2` index; maintenance now only reads metadata and skips threads it cannot evaluate (cheap `NULL` gate, backfilled lazily on next save).
- [ ] Verify with a profile/log that startup no longer touches thread blobs.
- [ ] jemalloc tunables (`madvise`, `dirty_decay_ms`/`muzzy_decay_ms`, `--purge-delay`) so RAM returns to OS.
- [ ] Trim GPUI caches/frame caches, drop unused `Entity`, close idle `LanguageServer`s, project search index limits, buffer glyph caches.
- [ ] Measure RSS before/after; enable recommended defaults on this device.

### 4. Token consumption (2026 techniques)
- [ ] Audit real request payload composition (input vs cache_read vs cache_write) from the stats DB; find biggest contributors (AGENTS.md, tool schemas, file bodies, history).
- [ ] Prompt-cache hygiene, tool-output truncation budgets, file-excerpt budgets, slimmer system prompt, compaction strategy, subagent context isolation, avoid re-reads.
- [ ] Add settings toggles; enable recommended defaults on this device.

### 5. Why models eat so many tokens
- [ ] Written analysis with numbers from the DB; list biggest contributors and concrete fixes.

### 6. Verify stats correctness
- [ ] Per-request rows sum correctly, no double-counting `cache_read` (`total_tokens()` already includes it), `saved_tokens` consistent.
- [ ] Provider/project populated for new rows; document migration limits for old rows.

### 7. Minimalist "AI agents only" mode
- [ ] Hide editor UI (tabs, panels, git, terminal, outline); show agent panel + composer only. Setting to toggle.

### 8. Dependency review
- [ ] Find heavy crates; feature-gate or remove; report sizes/build cost.

### 9. Experiment: earlier compaction vs tokens (RESEARCH, not a hard directive)
- [ ] Measure actual context usage of an agent session in my-zed.
- [ ] Test whether compacting **below** the 100k limit is safe and reduces `cache_read` + `input`.
- [ ] Allow the agent itself to trigger compaction earlier (configurable threshold).
- [ ] Measure failure mode: compaction -> model re-reads same files -> compacts again -> infinite loop. **Needs tests** (`agent_ui` GPUI tests + synthetic transcript simulation acceptable).
- [ ] Report findings in Russian with numbers.

# Findings

- Shell non-interactive: use `/home/nikita/.cargo/bin/cargo`.
- Host: 14 GB RAM, 12 cores. Release build with `-j 8` **OOMs**; use `-j 3..4`.
- Installed app: `~/.local/my-zed.app` (v1.31.0-my.16 installed). Release asset install via `releases/download/<TAG>/zed-linux-x86_64.tar.gz` + `rsync` works.
- `gh` unauthenticated; use direct asset URLs / `releases.atom`.
- Stats DB: 6598/6936 rows have empty `provider`/`thread_id` (pre-date columns). Current writer `crates/agent/src/thread.rs` `record_token_usage_stats` (~L3204) does populate them.
- `TokenUsage::total_tokens()` already includes cache_read — do not double count.
- Stats rows keyed `thread_id:prompt_id:request_seq`, upsert keeps max values.
- Stats writer: `crates/agent/src/thread.rs`. DB layer: `crates/agent/src/db.rs`. Stats UI: `crates/agent_ui/src/token_usage_page.rs` (`BUCKET_SECONDS=3600`). Composer indicator: `crates/agent_ui/src/conversation_view/thread_view.rs` `render_token_usage` (~L6159), `TokenUsageTooltip` (~L7449). Thread persistence: `crates/agent_ui/src/thread_metadata_store.rs`. Provider names: `crates/language_model/src/provider_names.rs`.
- HARD RULE: README `> [!IMPORTANT]` two lines already present; never remove them.
- Rust guidelines: no `unwrap`, no `mod.rs`, no abbreviations, no `let _ =` on fallible ops.

# Structure

- `crates/agent/src/db.rs` — token usage persistence + queries.
- `crates/agent/src/thread.rs` — records usage per request.
- `crates/agent_ui/src/token_usage_page.rs` — usage UI.
- `crates/agent_ui/src/conversation_view/thread_view.rs` — composer indicator, turn lifecycle.
- `crates/agent_ui/src/thread_metadata_store.rs` — per-thread metadata.
- `crates/language_model/src/provider_names.rs` — provider naming.
- `crates/agent/src/compaction*` — (locate) context compaction logic for experiment.

# Next

- Verify/build the `saved_tokens` change, then provider attribution, then the rest of previous tasks; build+install `v1.31.0-my.17`.
