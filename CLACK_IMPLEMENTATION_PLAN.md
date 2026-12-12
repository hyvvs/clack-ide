# Clack Implementation Plan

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

## Independent source-bound performance-review governance (12 December 2026)

- **Actual TF4 owner decision (not newly authorized here):** Frozen Draft PR #46 head `b7c7d0a5f9ba93af17642dce03df050fa436b5fa`, base `dddab1b9c4f035362c754c5111a39e3c209178a4`, owner-authenticated GitHub comment `7650033228`, approved exact gzip9 total growth **+10,197 B** (**197 B** above unchanged **+10,000 B** review trigger). Absolute hard total and named startup limits, both eager window graphs, and audited blocking production vulnerabilities passed. Original CI `48958943260` remains **9/10 PASS; frontend review-only FAIL**; owner approval never backdates a passing CI job.
- **Separate governance implementation:** Branch `governance/source-bound-performance-review-20261212` based on protected `main`, explicitly distinct from TF4 PR #46, existing unactivated governance Draft PR #50 (`88332584b8c0d9112f2879e17720e996a6816253`) and independent MCP Draft PR #51 (`1f3f870b48e82d2db1a91ca06700b5b0e5dc37b5`). Source `scripts/performance-review-verifier.mjs`, its adversarial regression suite, original source-matched gzip9 comparison cloned by exact Git blob from b7, authentic public GitHub owner/CI fixtures and a **proposed nonactivated read-only workflow**. Separate base/head jobs build source in isolated read-only contexts without persisted credentials; the adjudication job runs only trusted event-time governance source, independently measures built bytes, authenticates owner identity, checks live PR repo/head/base and exact growth, and inspects real source CI's ten jobs/essential security, functional and hard size steps. It can return `APPROVED_PERFORMANCE_ONLY`, never override other CI/security or release gates.
- **Circularity and trust stop:** Adding this code to frozen b7 changes HEAD SHA; merging it into `main` changes PR #46's baseline SHA. **Neither may retroactively consume the existing exact HEAD+base approval.** The new source is an independently tested governance development candidate, NOT a protected/deployed verifier or required check. Adoption for original base/head requires a genuinely trusted isolated protected governance revision; otherwise remeasure and obtain a new source/base-specific approval after baseline movement. No application of PR #50's final-acceptance candidate, branch ruleset, check-writing credential, merge or release. See `docs/performance-review-verification-candidate.md` for the precise threat model, test commands, integration trust path and unresolved PR #50 issuer/merge-time race dependencies.
- **Controlled build and roadmap:** Owner already authorized and created exact isolated Kingston `G:\clack-tf4-static-build-b7c7d0a5f9ba93af17642dce03df050fa436b5fa-controlled-20261212`; NTFS health, disk/volume identity, permission/read/write and 100 GiB capacity preflights passed (~177 GiB free). Last recorded Defender Tamper Protection is **False**; no native/NSIS build, exact-target scan, installed physical lifecycle 10/11, canonical TF4 gates or unavailable historical 17-step procedure is falsely marked PASS. Separate MCP Draft PR #51 source cross-platform CI `48964580982` completed: **9/10 jobs green, frontend failed only unchanged performance growth**, main review approval does not cover its new SHA. Its subsequent dependent progression remains MCP/Tool Fabric → durable Agent Runtime → Context Compiler → adaptive routing → Compute Fabric/platform → mandatory full-product UI/UX acceptance. Preserve all source/worktrees/stashes/rollback/history and safe measured storage cleanup.
- **Independent verifier hardening:** Bind owner decisions to the exact original run and attempt, verify all ten source-bound job IDs and the authentic failed comparison report and exit code, pin both CI and comparator Git blobs, reject redirected/out-of-scope artifacts, and re-read mutable GitHub facts. Isolate base/head builds on separate matrix runners and use attempt-specific artifact identifiers. Added a distinct read-only PR source-test workflow, not a required check. Local Node verification 18/18 PASS; YAML parses; authenticated live original frontend log fetched and matched the preserved report. Initial PR #52 full-product CI `48966997084`: 1 PASS, 6 FAIL, 1 SKIP, including lint and unchanged baseline Rust example E0601; no full-product pass or activation. Controlled reproducible build provenance, immutable action identities, protected issuer and merge-time freshness remain unqualified. Neither this branch nor PR #50 can consume the frozen approval after a base/head change.
