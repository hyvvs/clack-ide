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
