# Agent workflow: architect, tiers, and delegation

Detailed procedures for multi-agent work in Makepad. Standing rules live in
[AGENTS.md](../../AGENTS.md).

## Architect: Gemini 4 Neon (`agy`)

Gemini 4 Neon is the architect for plans and design decisions. Neon neither implements nor lands.

- **Plans (`local/plans/<topic>.md`)** are written at implementation level:
  - type definitions and signatures;
  - the files each slice touches;
  - algorithms with their invariants and cost;
  - named test cases with expected results;
  - a gate per slice.
- **When to consult Neon:**
  - before a lane commits to a new architecture or redesign;
  - when a diagnosis has failed twice;
  - to review a lane's design or direction;
  - for optimisation strategy.
  Include evidence in the ask: files, logs, measurements, and what was ruled out.
- **Briefs:** A lead briefs each slice from the plan's own words, quoted rather than paraphrased. Neon checks the brief against the plan before implementation starts.
- **Disagreements:** If a lead or implementer finds the plan wrong against the code, send the finding back to Neon for a ruling rather than redesigning around it.
- **Post-land review:** After a slice lands, Neon reviews its diff against the plan; deviations are fixed forward (landing never waits for this review).
- **Running Neon:** Main and lane leads run Neon read-only in the background with stdin closed:
  ```sh
  agy -p "<brief>" --model gemini-4-neon-xhigh --sandbox \
    --dangerously-skip-permissions --output-format text \
    --print-timeout 0s < /dev/null > <answer.md>
  ```
  - Quote the user's standing note at the top and open with the bigger picture.
  - State that the consult is read-only (no edits, builds, runs, git changes, or network).
  - Do not use plan mode (it lacks listing and search tools).
  - Save answers to `neon-*.md` beside the question in `local/agent_state/<topic>/`.
  - Check `git status` in each checkout afterwards.

## Three-tier execution chain

1. **Opus 5.5 (main and lane leads):** Assigns tasks, owns design, research, and hard diagnosis, and reviews and lands every diff from below.
2. **Sonnet 5.5 or Codex `gpt-6.2-astra`:** Well-specified implementation (spelled-out code, ports of a reference function, test scaffolding, fixes with known causes). At `-c model_reasoning_effort=xhigh`, `gpt-6.2-astra` also takes harder implementation on a tight leash: the brief names the allowed files and small steps with stop conditions and `HAND BACK`; every diff is read and `git diff --stat` checked against the file list before commit. It lands nothing and makes no design calls, though it may provide a second-opinion design review beside Neon.
3. **Haiku or Codex `gpt-6.1-sol`:** Mechanical work (renames, deletions, call swaps to existing APIs, test updates, runs/reruns, log sweeps, summaries). Writes no new logic.

## Running Codex and `agy` Opus jobs

Lanes keep one or two Codex or `agy` Opus jobs running alongside Neon consults and start no other agents (main spawns Sonnet and Haiku helpers).

### Codex (`codex exec` / `codex exec resume`)

Run from the normal user environment (real `HOME` — a changed `HOME` or `CODEX_HOME` fails with 401; open stdin hangs it) with a sandbox that allows `makepad check` and `devhub test <lane> <pkg> --live` over Unix sockets:

```sh
codex exec -C <worktree root> -m <model> --enable network_proxy \
  -c 'default_permissions="lane"' -c 'permissions.lane.extends=":workspace"' \
  -c 'permissions.lane.network.enabled=true' -c 'permissions.lane.network.mode="limited"' \
  -c "permissions.lane.network.unix_sockets={\"$HOME/.makepad/devhub/devhub.sock\"=\"allow\",\"/tmp/makepad-$(id -u)\"=\"allow\"}" \
  "<brief>" < /dev/null
```

- The network proxy lists no domains, keeping direct TCP and web closed.
- `-C` must be the worktree root (even for work in a nested half, because `makepad check` writes `<worktree root>/target/relax`). If a job must start in a nested half, also pass:
  `-c 'permissions.lane.filesystem={"<worktree root>/target/relax"="write"}'`.

### Claude Opus 5.5 through `agy`

Uses `--model claude-opus-5-5-high` (separate quota) with the same `agy` invocation as Neon (`> <log.md>` from the lane worktree, background, closed stdin). It takes the same tight-leash work as `gpt-6.2-astra` xhigh, plus evidence-backed diagnosis and second-opinion reviews, and lands nothing.

- Because `agy`'s sandbox blocks the devhub socket, the brief must name the exact commands allowed outside it (`makepad check`, `devhub test`, `devhub job`).
- Check `git status` in every checkout afterwards.

## Attribution, nesting, and hand-backs

- **Co-authors:**
  - Codex code: `Co-Authored-By: Codex <267193182+codex@users.noreply.github.com>` (links GitHub's `codex` account; do not use `noreply@openai.com`).
  - `agy` Claude Opus 5.5 code: `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
  - Relax carries copy every co-author line from the work commits they carry.
- **No nested agent CLIs:** Do the task yourself; never launch `claude`, `codex`, `grok`, or `agy` as a subprocess (only a lead's own Codex, `agy` Opus, and Neon consults are exempt).
- **Hand back cleanly:** If a task is too hard or the brief is insufficient, stop and end with `HAND BACK: <reason>` plus what you found and changed.
- **Resume:** Resume a finished lane with its context for follow-ups instead of starting a fresh one.
