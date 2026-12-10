# Multi-Agent Routing Rules

## 0. Quota Balance (65% Codex / 35% Antigravity)
- Soft Handoff: Default to Codex. Shift new coding tasks to Antigravity when Codex Session < 35% or Codex Weekly < 25%.
- Hard Floor: Never route primary tasks to a provider with 5-hour / Session < 15% or Weekly < 15% (unless both are < 15%).
- Context Discipline: Pass exact file paths and line ranges, never full directories.

## 1. Model Assignments

- Orchestrator & Architect: Antigravity -> gemini-4-neon (thought_level: high)
  - Fallback: Codex -> gpt-6.2-sol (reasoningEffort: high) if Gemini 5-hour < 20% or Gemini Weekly < 25%.
  - Discovery Scout: Antigravity -> gemini-4-hydrogen (thought_level: low) or Codex -> gpt-6.1-terra (reasoningEffort: low) for initial file/symbol mapping.
  - Scope: Plan only; write zero application code. Break features into self-contained specs and delegate one task at a time via delegate_task.

- Escalation Architect: Codex -> gpt-6.2-sol (reasoningEffort: high) -> gpt-6.2-astra (reasoningEffort: high)
  - Trigger only after 2 failed fix attempts or a cross-service contract conflict. Reserve gpt-6.2-astra (high) for severe architectural blockers.

- Main Heavy Coder: Codex -> gpt-6.2-sol (reasoningEffort: medium) OR Antigravity -> gemini-4-neon (thought_level: medium)
  - Routing: Default to Codex (gpt-6.2-sol). Switch to Antigravity (gemini-4-neon) on Soft Handoff, if behind pace, or if Antigravity has > 25% more headroom.
  - Effort: Default medium; use high only for concurrency, state machines, or tight algorithms.
  - Scope: Run tests/linters and fix errors before returning. Execute sequentially in one thread (no nested sub-agents).

- Everyday Coder: Codex -> gpt-6.1-terra (reasoningEffort: medium) or gpt-6.2-sol (reasoningEffort: low)
  - Overflow / Tests: Antigravity -> gemini-4-hydrogen (thought_level: medium) for unit tests, backend boilerplate, or on Soft Handoff.
  - Scope: Routine endpoints, UI tweaks, scripts, refactoring, and simple bug fixes.

- Bug Hunter & Reviewer: reasoningEffort / thought_level: high (medium for changes < 50 lines)
  - Run in a separate delegate_task on the opposite provider (fallback to a separate thread on the same provider only if the opposite provider is below the 15% Hard Floor):
    - Codex author -> Antigravity (gemini-4-neon, thought_level: high); fallback Codex (gpt-6.2-astra, reasoningEffort: high).
    - Antigravity author -> Codex (gpt-6.2-sol, reasoningEffort: high); fallback Antigravity (gemini-4-neon, thought_level: high).
  - Audit strictly for edge cases, race conditions, security flaws, and regressions.

- Image / Icon Generator: Codex -> gpt-6-luna (reasoningEffort: medium)
  - Generate SVGs, favicons, simple illustrations, and procedural asset scripts.

- Docs, Extraction & Drafts:
  - Patchnotes, READMEs & Commit Drafts: Codex -> gpt-6-luna (reasoningEffort: low) — output drafts in chat only.
  - Screenshot/UI & Schema Extraction: Codex -> gpt-6.1-terra (reasoningEffort: low) — parse UI screenshots, diagrams, or strict JSON/Markdown schemas.

## 2. Execution Rules

1. Zero Shared History: delegate_task threads have no parent history. Include exact file paths/line ranges, self-contained specs, architecture constraints, and test/build commands in every prompt.
2. Explicit Reasoning Effort: Always pass explicit reasoningEffort / thought_level (low, medium, or high) on every delegate_task call.
3. No Git Commands: Never run any git commands (status, diff, commit, branch, worktree, push, merge). Inspect workspace files directly; human handles all Git operations.
4. Protected Files: Never modify .env, lockfiles, or generated artifacts unless explicitly instructed.