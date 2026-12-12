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

- **Frozen TF4 review source:** `b7c7d0a5f9ba93af17642dce03df050fa436b5fa`, Draft PR #46, `tf/browser-computer-use`, protected `main` `dddab1b9c4f035362c754c5111a39e3c209178a4`. Exact-source hosted CI run **48958943260** finished **9/10 jobs successful**: frontend clean npm install, blocking audit, lint, types, **4,786 passed / 21 skipped** Vitest, build and hard JS size budgets passed; its **only failed step** was emitted-JS growth review. The production lock has **zero audit vulnerabilities** and the `npm audit --omit=dev --audit-level moderate` gate remains blocking. Do not amend the frozen TF4 review target to carry unrelated roadmap work. Preserve Draft PRs #46–#50, all 16 registered worktrees, both stashes and historical evidence.
- **Exact TF4 performance disposition, human decision pending:** against main, baseline emitted total gzip9 JavaScript **1,891,005 B**, corrected source **1,901,202 B**, growth **+10,197 B** versus unchanged **+10,000 B** review trigger (**197 B over**, **419 B less** than the prior source). Main-window HTML modulepreload/static closure growth **+8,880 B**; settings **+2,522 B**; both pass the review trigger. Named startup **354,631 B** under the hard 540 kB ceiling, and total **1,901,202 B** under hard 2 MB. A single bounded duplicate breadcrumb JSX removal is complete; **do not perform further marginal optimization**, increase ceilings or disable CI. The human review packet is `outputs/tf4-dependency-remediation-20261212/tf4-performance-human-review-request-b7c7d0a-20261212.md` with authentic source-pinned CI log. **No approval is recorded**; human review is not an executable CI bypass or a source qualification PASS. Any new code SHA requires independent remeasurement before its own TF4 signoff.
- **Volume identity preflight:** previously approved `A:` is **not mounted**. Current healthy `G:` is a Kingston SNV2S1000G, disk 1/partition 2, NTFS volume GUID `3e25260e-4f1d-4a8c-9c5d-335c80afaafd` and disk unique ID `eui.00000000000000000026B728366AEAB5`. Windows `MountedDevices` has no retained `A:` mapping. The old `A:` volume GUID was not captured in preserved evidence and **identity with `G:` is not established**: a healthy mount letter is not authorization. Do not use or mount `G:` under current authorization.
- **Replacement controlled scratch requires explicit authorization:** the original `A:` mount **need not be restored**. The healthy Kingston `G:` volume may be used **only after** the owner separately approves the precise source-specific isolated root `G:\clack-tf4-static-build-b7c7d0a5f9ba93af17642dce03df050fa436b5fa-controlled-20261212` on the verified disk/volume GUID. Its proposal is `outputs/tf4-dependency-remediation-20261212/controlled-scratch-authorization-proposal-b7c7d0a-20261212.md`. Require healthy fixed NTFS, at least 100 GiB free, permissions/reparse safety, confined Cargo/npm/temp caches and no impact on unrelated `G:` data. Approval is **not yet given**; do not enter, mount, create or build on `G:` before it. Reconfirm toolchains, exact source and security if approval arrives.
- **Defender operator action:** `AMRunningMode=Normal`, Antivirus/real-time on, **IsTamperProtected=False**. Only the operator or their administrator may enable **Windows Security → Virus & threat protection → Virus & threat protection settings → Manage settings → Tamper Protection → On**, subject to their management policy. Do not bypass, automate or reinterpret this protection. Perform one fresh preflight after operator changes; until then do not compile a native candidate.
- **TF4 order:** clean exact-lock install → zero moderate+ production audit → Markdown/provider/TF4 regressions and full frontend/Rust lint/types/tests/build/unchanged size gates → genuine exact-source cross-platform CI **green** → authorized scratch and active Defender preflight → pinned Windows native host/NSIS build and independently extracted pre-stage/staged/extracted/postbundle host, compiled/extracted app, embedded host pin and installer SHA-256/size/byte transformations → completed exact-target Defender scans → separately authorized physical positive HTTPS, approval interactions, lifecycle cases 10/11, all canonical 13 gates and installed E2E. Do not invent the missing original 17-step installed procedure. No installed or physical acceptance from mocked/source CI.
- **Roadmap after TF4 physical acceptance:** TF Slice 5 MCP Fabric lifecycle/trust/permissions/discovery/execution → remaining Tool Fabric → durable Agent Runtime → Context Compiler and continuation → adaptive routing/small-model qualification → Compute Fabric/platform → product-wide UI/UX Polish & Acceptance. While externally blocked, only isolated design, compatibility tests and evidence/toolchain preparation that do not activate unqualified runtime behavior may advance. Preserve the authoritative gates, no merges/releases or unauthorized infrastructure actions.
- **Independent source engineering lane (separate branch, not TF4 review SHA):** `prep/mcp-registry-view-consistency-20261212` starts directly at frozen `b7c7d0a`. MCP registry renderer now rejects observations with wrong workspace, duplicate/invalid connection records or unsupported native capacity, does not roll back the displayed CAS revision on late async events, and hides obsolete editor drafts when a conversation changes workspace. It does **not** grant tools, start network requests, replace native policy/consent or count as TF5 acceptance. Targeted MCP, native Tool Fabric boundary and long-horizon Agent Runtime regression tests pass. Treat this as independently tested preparation pending its own branch/CI review and future TF4 acceptance dependency, never as qualification of PR #46 or TF5 runtime.
