# Clack Implementation Plan

## Standing Repository Storage Lifecycle (all future engineering milestones)

- **Before and after** a substantial build, test, qualification or implementation milestone, inspect free space and filesystem health on the approved CLACK workspace and scratch volumes. Identify obsolete generated Rust incremental/output directories, frontend `dist`/Vite caches, npm caches, Python bytecode and temporary fixtures. Favor reuse of compatible caches and keep all writable build outputs, temporary files and caches on qualified healthy storage; preserve the controlled Windows builder's established **100 GiB free scratch minimum**.
- Remove only files demonstrably owned by the approved CLACK project and reproducible, unnecessary, inactive and no longer needed for diagnostics, qualification, rollback or acceptance. Verify the absolute target and nested worktree/evidence ownership before any recursive deletion, check active processes and retain unique source-pinned artifacts and logs. A generated-looking directory is **not** by itself permission to remove it. Preserve all sources and uncommitted edits, registered Git worktrees and stashes, user files, qualified binaries, rollback artifacts, historical incidents and evidence.
- Never weaken a build or security prerequisite to reclaim capacity; never repair, reformat or modify an unhealthy filesystem; do not enter an unapproved drive or change Windows security controls. If sufficient qualified scratch is unavailable, fail closed and report the exact blocker rather than improvising an alternate location.
- At each substantial milestone, record free space **before and after**, actual bytes reclaimed, the exact safe generated items removed (or none), evidence and artifacts retained, and any remaining storage-health/capacity limitations. Keep cleanup proportional to the engineering task and do not duplicate administrative investigations.

## Preserved Terax Systems

- Keep the Tauri 2 + Rust backend as the only authority for filesystem, shell, git, PTY, keychain, and provider-network access.
- Keep the React + TypeScript frontend, xterm.js native PTY terminal, CodeMirror editor, explorer, source-control panel, preview pane, settings window, AI chat, approval cards, plan mode, subagents, and local provider flow.
- Keep the existing AI SDK transport and tool approval model. Goose is a reference for architecture and security patterns, not a replacement UI or runtime.

## Goose Capabilities Adapted In This Pass

- Product-level Clack rename with compatibility for existing Terax settings and keychain entries.
- Provider registry hardening around real, selectable providers already supported by Terax: OpenAI, Anthropic, Google, xAI, Cerebras, Groq, DeepSeek, Mistral, OpenRouter, OpenAI-compatible endpoints, LM Studio, MLX, and Ollama.
- Backend ACP detection boundary for Codex, Claude, and Amp adapters. ACP providers stay hidden from model selection until an end-to-end provider execution bridge exists.
- Auto-update UI and Tauri updater wiring are disabled until Clack has its own release channel and signing key.

## Goose Capabilities Intentionally Not Exposed Yet

- MCP extension manager, recipes, Goose-style codebase analysis, enhanced edit-model rewriting, and full ACP provider execution are not exposed in UI in this pass.
- These need real lifecycle, approval routing, cancellation, error reporting, and tests before becoming visible controls.

## Integration Boundaries

- Rust Tauri commands remain the OS boundary.
- Provider secrets remain in OS keychain. Legacy Terax keychain service names are read for migration, but new writes use Clack service names.
- ACP detection checks real local binaries only and returns actionable setup messages. It does not execute agents or bypass Clack approvals.
- Project memory prefers `CLACK.md` and falls back to existing `TERAX.md` files for workspace compatibility.
- Incomplete Goose features are documented here instead of shown as clickable UI.

## Functional Tests

- Frontend: provider registry tests, settings compatibility tests, typecheck, lint, and Vitest.
- Rust: ACP detection unit tests, existing fs/net/secrets/git/pty tests, format check, clippy, and cargo tests.
- Build: `npm run tauri build` when platform dependencies are present.

## TF4 Controlled Qualification and Roadmap Dependency Checkpoint (2026-12-12)

- **Source starting point:** `adb61c0770eafd3dee82d03c9aae536d73b3c368`, Draft PR #46, `tf/browser-computer-use`; protect `main`, Draft PRs #47–#50, all 16 registered worktrees, both stashes and historical evidence. The remediated production lock has zero npm audit findings; the CI `npm audit --omit=dev --audit-level moderate` gate remains blocking. Do not treat historical 10/10 CI or static bundles as qualification of a later source.
- **Existing performance evidence:** against `main` `dddab1b9c4f035362c754c5111a39e3c209178a4`, baseline emitted total gzip9 JavaScript is **1,891,005 bytes**; remediated TF4 source emitted **1,901,621 bytes**, **+10,616 bytes** against the unchanged **10,000-byte growth-review threshold**. Exact HTML modulepreload growth was **+9,299 bytes** (main window) and **+2,522 bytes** (settings); neither eager window requires growth review. The absolute JavaScript budget passed. This is a **review trigger still outstanding**, not an authorized waiver. A single scoped elimination of duplicated file/directory breadcrumb JSX is under separate exact-source qualification; measure its result, never predict savings from source lines alone. If insufficient, preserve exact CI gzip9 results, security benefit, absolute bundle/size-limit receipt and startup impact in a human performance-review packet and keep CI red pending review.
- **Volume identity preflight:** previously approved `A:` is **not mounted**. Current healthy `G:` is a Kingston SNV2S1000G, disk 1/partition 2, NTFS volume GUID `3e25260e-4f1d-4a8c-9c5d-335c80afaafd` and disk unique ID `eui.00000000000000000026B728366AEAB5`. Windows `MountedDevices` has no retained `A:` mapping. The old `A:` volume GUID was not captured in preserved evidence and **identity with `G:` is not established**: a healthy mount letter is not authorization. Do not use or mount `G:` under current authorization.
- **Explicit-authorization alternative, not approved:** if the original healthy `A:` cannot be restored, propose **only** a new isolated, source-specific `G:\clack-tf4-static-build-<exact-head>-controlled` directory, created and used *after* separate user authorization of that exact path and volume identity; require healthy fixed NTFS, at least 100 GiB free, no existing path/reparse points, isolated Cargo/npm/temp caches and no impact on unrelated `G:` data. The proposal authorizes no operations itself. Reconfirm current identity, approvals, security, toolchain and source before any creation or build.
- **Defender operator action:** `AMRunningMode=Normal`, Antivirus/real-time on, **IsTamperProtected=False**. Only the operator or their administrator may enable **Windows Security → Virus & threat protection → Virus & threat protection settings → Manage settings → Tamper Protection → On**, subject to their management policy. Do not bypass, automate or reinterpret this protection. Perform one fresh preflight after operator changes; until then do not compile a native candidate.
- **TF4 order:** clean exact-lock install → zero moderate+ production audit → Markdown/provider/TF4 regressions and full frontend/Rust lint/types/tests/build/unchanged size gates → genuine exact-source cross-platform CI **green** → authorized scratch and active Defender preflight → pinned Windows native host/NSIS build and independently extracted pre-stage/staged/extracted/postbundle host, compiled/extracted app, embedded host pin and installer SHA-256/size/byte transformations → completed exact-target Defender scans → separately authorized physical positive HTTPS, approval interactions, lifecycle cases 10/11, all canonical 13 gates and installed E2E. Do not invent the missing original 17-step installed procedure. No installed or physical acceptance from mocked/source CI.
- **Roadmap after TF4 physical acceptance:** TF Slice 5 MCP Fabric lifecycle/trust/permissions/discovery/execution → remaining Tool Fabric → durable Agent Runtime → Context Compiler and continuation → adaptive routing/small-model qualification → Compute Fabric/platform → product-wide UI/UX Polish & Acceptance. While externally blocked, only isolated design, compatibility tests and evidence/toolchain preparation that do not activate unqualified runtime behavior may advance. Preserve the authoritative gates, no merges/releases or unauthorized infrastructure actions.
