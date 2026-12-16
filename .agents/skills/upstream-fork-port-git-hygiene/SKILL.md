---
name: upstream-fork-port-git-hygiene
description: >-
  Configure and audit Git repositories for fork-based game porting projects
  (separate upstream/origin remotes, no_push safety lock, copyright/100MB binary
  exclusions, upstream .gitignore pitfalls, and concurrent-session safety).
  Use when setting up a fork for a port, staging docs or skills blocked by upstream
  .gitignore, auditing staged files before push, or handling shared directories
  with another active agent session.
---

# Upstream Fork & Copyright-Safe Porting Git Hygiene

## 1. Safe Dual-Remote & Branch Topology
- Rename the upstream clone remote to `upstream` and **disable pushing to it**:
  ```bash
  git remote rename origin upstream
  git remote set-url --push upstream no_push
  git remote add origin https://github.com/<user>/<fork-repo>.git
  git checkout -b r36h-port
  ```
- Keep `main` clean for `git fetch upstream && git merge upstream/main`; commit all port work on the dedicated branch (`r36h-port`).
- **Archiving Rejected Prototypes**: Before reverting a failed/inconclusive experiment from the active port branch (`r36h-port`), branch off (`git checkout -b exp/<name>`), stage **only** the experiment files (leaving unrelated unstaged doc edits untouched), audit staged extensions, commit & push to `origin`, then `git checkout r36h-port` to revert cleanly while preserving unstaged docs and summarizing empirical findings in `KNOWLEDGE.md`.

## 2. Protecting Copyrighted & >100 MB Game Artifacts
- **Never commit or push** retail game assets, compiled guest binaries derived from copyrighted executables (`.wasm`, `.cwasm`, `sims_guest.json`), or save data (`gamedata/`, `saves/`).
- Place machine-local cache directories (e.g., `/build_cache/`, `*.cwasm`) in `.git/info/exclude` and add subfolder `.gitignore` files inside custom port directories (`crates/<host>/.gitignore`, `ports/.gitignore`) without modifying upstream's root `.gitignore`.
- Before every commit or push, audit staged files for disallowed extensions:
  ```bash
  git diff --cached --stat
  git diff --cached --name-only | grep -iE '\.(exe|dll|wasm|cwasm|far|iff|mp3|wav|bmp|png|jpg|ttf|json)$' || echo "CLEAN"
  ```

## 3. Upstream `.gitignore` Traps (`*.[mM][dD]`)
- If `git add` silently skips new docs or skills (`AGENTS.md`, `KNOWLEDGE.md`, `PLAN.md`, `.agents/skills/*/SKILL.md`), diagnose with:
  ```bash
  git check-ignore -v AGENTS.md KNOWLEDGE.md PLAN.md .agents/skills/r36h-wasm-aot-porting/SKILL.md
  ```
- For top-level docs matched by an upstream wildcard (`*.[mM][dD]`), use `git add -f <files>` rather than editing upstream's root `.gitignore` (once tracked, future edits are tracked automatically).
- For `.agents/skills/`, add `.agents/.gitignore` containing `!*.md` and `!*.MD` so workspace skills are tracked cleanly on every machine without modifying upstream `.gitignore`.
- Upstream `.gitignore` may also ignore helper folders (e.g., `/scripts`) and compiled shared libs (`*.so`): add `*.so` to subfolder `ports/.gitignore`, and stage port scripts under `/scripts` via `git add -f scripts/<file>` without editing upstream's root `.gitignore`.
- To keep active roadmaps (`PLAN.md`) concise (`< 10 KB`) while preserving historical logs, archive completed phases in `plans/` with a local `plans/.gitignore` containing `!*.md` and `!*.MD`.

## 4. Concurrent Session Guardrail
- If **another agent/session is actively working** in the same repository directory, **immediately stop all Git index/HEAD mutations** (`git add`, `git commit`, `git checkout`, `git reset`) and overlapping file edits from this session to prevent `.git/index.lock` races and partial/corrupted commits. Hand off staging, committing, and pushing to the active session once it reaches a clean checkpoint.
