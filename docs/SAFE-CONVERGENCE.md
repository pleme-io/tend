---
kind: explanation
checked: 2026-12-15
---

# Safe Convergence — typed DriftEvent + Reaction matrix

> **Status:** draft (2026-05-28). Authored after the 233-repo mid-rebase
> wedge incident (every pleme-io repo stuck on a substrate-bump rebase
> with flake.lock conflict, none auto-recovered). The design below
> answers the operator's directive *"design tend so it is always
> achieving state safely"* — typed primitives that turn every observed
> drift class into an auto-action OR a typed escalation, never silent
> failure or work loss.

This document complements
[`OPERATOR-DESIGN.md`](OPERATOR-DESIGN.md) (the K8s operator surface)
and [`ARCHITECTURE.md`](ARCHITECTURE.md) (the workspace shape). It
extends the existing M5 `DriftEvent` + M6 reaction loop with a
complete typed coverage of every drift class observed in the field.

---

## 1. Problem statement

Across ~775 pleme-io repos + akeyless org workspaces, `tend pull` /
`tend reconcile` today produces opaque "dirty skipped" / "pull failed"
buckets that require per-repo operator investigation. The 2026-05-28
incident exposed the failure mode:

- A fleet operation (substrate-bump) started rebases on 233 repos.
- Each rebase conflicted on `flake.lock` (single file, every repo).
- All 233 sat in stuck state until a single `git rebase --abort`
  swept them clean.
- During that wedge, `tend pull` reported "245 dirty skipped" with no
  signal that the dirty class was *uniformly recoverable*.

**Root cause:** tend treats every "dirty tree" as opaque. The operator
has no typed view of *why* a repo is dirty, and tend has no typed
action to take when the *why* is mechanical.

---

## 2. Typed DriftEvent enum

```rust
// tend-types/src/drift.rs
#[derive(Debug, Clone, Serialize, Deserialize, DeriveTataraDomain)]
#[tatara(keyword = "defdrift")]
pub enum DriftEvent {
    // ── Auto-recoverable ─────────────────────────────────────────────
    /// Local branch has no upstream tracking — auto-set from remote HEAD.
    NoUpstream { branch: String },

    /// Upstream renamed its default branch (master→main, etc).
    BranchRenamed { local: String, remote_head: String },

    /// Local is N commits behind origin — fast-forward applies.
    Behind { commits: u32 },

    /// Working tree has only flake.lock or lock-file-class changes.
    /// Safe to discard (we re-derive locks from flakes anyway).
    UncommittedLockfileOnly { paths: Vec<PathBuf> },

    /// In-progress rebase with conflicts ONLY in known lock/generated
    /// files (flake.lock, Cargo.nix, package-lock.json, …). The
    /// dominant 2026-05-28 wedge class.
    MidRebaseLockOnly {
        onto: ObjectId,
        pending: ObjectId,
        conflict_files: Vec<PathBuf>,
    },

    // ── Operator decision ───────────────────────────────────────────
    /// Local is ahead of origin — operator decides push vs reset.
    Ahead { commits: u32 },

    /// Diverged: ahead AND behind — operator decides merge/rebase/reset.
    DivergedHistory { ahead: u32, behind: u32 },

    /// Working tree has substantive uncommitted changes (not lock-only).
    UncommittedSubstantive { stats: DiffStat },

    /// In-progress rebase with conflicts in source files.
    MidRebaseSubstantive {
        onto: ObjectId,
        pending: ObjectId,
        conflict_files: Vec<PathBuf>,
    },

    /// In-progress merge or cherry-pick — operator started for a reason.
    MidMerge { merge_head: ObjectId, conflict_files: Vec<PathBuf> },
    MidCherryPick { commit: ObjectId },

    /// Stash present — preserve operator's WIP context.
    StashPresent { count: u32 },

    // ── Cannot self-heal ────────────────────────────────────────────
    /// Upstream returned 404 / removed / archived.
    UpstreamGone { last_known_url: String },

    /// Directory exists but is not a git repo (placeholder / stub).
    StubDirectory,

    /// `.git/` is corrupted (no HEAD, dangling refs, etc).
    GitFsCorruption { details: String },
}
```

Every variant is typed-emission-compliant: pattern-match exhaustiveness
prevents adding a new drift class without also adding its policy entry.

## 3. Typed Reaction matrix

```rust
#[derive(Debug, Clone, Serialize, Deserialize, DeriveTataraDomain)]
#[tatara(keyword = "defreaction")]
pub enum Reaction {
    /// Nothing to do — log and continue.
    NoOp,

    /// Auto-apply a typed remediation. Reflog-recoverable.
    AutoAct {
        action: RemediationAction,
        pre_state: ObjectId,         // for reflog recovery
        evidence: String,             // why this is safe
    },

    /// Surface to operator. Job ends in a typed "needs operator" phase.
    Escalate {
        reason: String,
        suggested_commands: Vec<String>,
    },

    /// Mark repo as orphaned in workspace config. Skip future ticks
    /// until operator un-quarantines.
    Quarantine { reason: String, marker_path: PathBuf },
}

pub enum RemediationAction {
    AbortRebase,
    AbortMerge,
    AbortCherryPick,
    SetUpstream { remote: String, branch: String },
    FastForward,
    Fetch,
    DiscardLockOnly { paths: Vec<PathBuf> },
    RenameBranch { from: String, to: String },
}
```

### Default policy

| DriftEvent | Default Reaction |
|---|---|
| `NoUpstream` | `AutoAct(SetUpstream)` — detect remote HEAD via `git remote show origin`, set tracking, retry pull |
| `BranchRenamed` | `AutoAct(RenameBranch + Fetch + FastForward)` |
| `Behind` | `AutoAct(FastForward)` |
| `UncommittedLockfileOnly` | `AutoAct(DiscardLockOnly)` — lockfiles are derived, never source-of-truth |
| `MidRebaseLockOnly` | `AutoAct(AbortRebase)` — the dominant 2026-05-28 wedge class |
| `Ahead` | `Escalate("Local commits not on origin — operator must push or drop")` |
| `DivergedHistory` | `Escalate("History diverged — operator must rebase/merge/reset")` |
| `UncommittedSubstantive` | `Escalate("WIP — operator must commit, stash, or discard")` |
| `MidRebaseSubstantive` | `Escalate("Source-file conflicts — operator resolves")` |
| `MidMerge`/`MidCherryPick` | `Escalate("Operator-initiated; preserve")` |
| `StashPresent` | `NoOp` — never touch stashes |
| `UpstreamGone` | `Quarantine("Upstream 404")` |
| `StubDirectory` | `Escalate("Mark with tend placeholder or rm -rf")` |
| `GitFsCorruption` | `Escalate("git fsck required")` |

## 4. Safety invariants (load-bearing)

These are the rules every auto-action MUST satisfy. Violating any one
makes the action `Escalate` instead.

1. **Never lose unpushed commits.** Auto-actions never `reset --hard`
   away commits that aren't on `origin/<remote_head>`.
2. **Never discard uncommitted changes that aren't lock-class.** The
   `DiscardLockOnly` action's classifier MUST refuse any file outside
   the typed `LOCKFILE_ALLOWLIST`
   (`flake.lock`, `Cargo.nix`, `package-lock.json`, `yarn.lock`,
   `Gemfile.lock`, `Pipfile.lock`, `poetry.lock`, `pnpm-lock.yaml`,
   `bun.lockb`, `composer.lock`, `go.sum`).
3. **Never touch stashes.** A stash is operator state; tend treats
   it as opaque.
4. **Reflog-recoverable.** Every `AutoAct` records the pre-action
   ObjectId in the audit log. `tend report` includes a one-liner
   recovery command per action.
5. **Pre-condition re-check at apply time.** Detection and action
   may be milliseconds apart, but git state can change. The action
   re-checks its pre-condition immediately before mutating;
   mismatch → abort the action, re-emit drift event next tick.
6. **Idempotent.** Applying the same auto-action twice MUST produce
   the same state (or noop on the second pass). The detect→react
   loop runs continuously; non-idempotent actions cause oscillation.
7. **Per-repo policy override.** Workspace config can set
   `auto_recover_policy: { repo_name: strict | default | aggressive | off }`.
   `strict` = `Escalate` even on lock-only classes. `off` = full
   skip (no detection either).
8. **New drift classes default to `Escalate`.** Adding a `DriftEvent`
   variant without a matching policy entry compiles BUT yields
   `Escalate("unclassified drift")` at runtime — never silent auto-action.

## 5. Implementation milestones (Viggy Method)

| M | Scope | Notes |
|---|---|---|
| M1 | `tend-types/src/drift.rs` — typed enums + `DeriveTataraDomain` | Lisp authoring of policies via `(defreaction …)` |
| M2 | `tend-detector` crate — `DriftDetector` trait + impls (HeadCheck, MergeStateCheck, TrackingCheck, RebaseStateCheck, LockfileClassifier) | Pure functions; each impl independently testable |
| M3 | `tend-reactor` crate — `ReactionPolicy` trait + default policy matrix + shikumi-tiered config override | New tlisp surface: `(defreaction-policy …)` per workspace |
| M4 | Wire into `tend reconcile` — typed `ConvergenceReceipt` replaces the opaque "dirty skipped" bucket | One Job per repo; output sink captures `(DriftEvent, Reaction, Outcome)` triples |
| M5 | `tend daemon` — auto-recover on detection; `Escalate` reactions emit ntfy alerts via the existing observability path | Continuous convergence (Viggy Method peer of pangea-operator) |
| M6 | `tend report --convergence` — operator-facing rollup grouped by reaction class | Lets operator see "X repos auto-recovered, Y waiting on decision, Z quarantined" |

## 6. Composition with existing primitives

- **shigoto** — each `(DriftEvent, Reaction)` pair becomes a typed
  `DriftReactionJob` in the scheduler. Audit log already exists.
- **shikumi** — `auto_recover_policy` per workspace lives in
  `~/.config/tend/config.yaml` under `[workspaces.<name>.recovery]`.
- **promessa / Viggy** — the lattice expression *"every clean repo is
  fast-forwarded to its origin HEAD"* becomes a typed promessa
  reconciled tick-by-tick. OutcomeChain attests each convergence.
- **pleme-io-github-posture** — `UpstreamGone` events feed back into
  the org's repo catalog as "repo deleted upstream — remove from
  workspace?" prompts.

## 7. The 2026-05-28 incident, replayed under this design

| Stage | Pre-design behavior | With Safe Convergence |
|---|---|---|
| Operator runs `tend pull` | "245 dirty skipped" — opaque | "233 `MidRebaseLockOnly` events → 233 `AutoAct(AbortRebase)` applied" |
| Resolution time | Manual investigation + mass-abort script | 0 — tend daemon auto-applies within one tick |
| Audit trail | shell history + reflog | typed `ConvergenceReceipt` per repo + OutcomeChain attestation |
| Operator awareness | "lots of dirty repos" | "fleet auto-recovered from substrate-bump wedge" notification |
| Recovery if wrong | Per-repo `git reflog` archaeology | One typed command: `tend undo --action <action-id>` |

## 8. Anti-patterns this design forbids

- **Opaque "dirty" buckets.** Every dirty-class repo has a typed
  drift event; no bucket exists for "unclassified dirty."
- **`git rebase --abort` in shell glue.** Mass-actions go through the
  typed `RemediationAction` enum, never ad-hoc shell.
- **Silent skip.** `Escalate` always produces an operator-visible
  signal (status job phase + audit-log entry + optional ntfy).
- **Auto-actions without reflog recording.** Every `AutoAct` writes
  pre/post ObjectIds; "what did tend just do?" is one query away.

## 9. Open questions

1. **`UncommittedLockfileOnly` policy default** — auto-discard or
   escalate? Discard is the right answer when the lockfile is
   derived (Nix/Cargo), but some operators commit lock content
   intentionally (npm, Python). Per-workspace override resolves;
   default could be `Escalate` until operator opts in.

2. **Cross-repo concurrent operations** — if a fleet operation
   (substrate bump) starts rebases on 100+ repos and tend daemon
   reacts mid-operation, do we race the orchestrator? Resolution:
   workspace-level `lockfile` (in `~/.config/tend/state/`) that
   declared fleet operations grab, signaling tend to pause
   detection until the operation completes (or times out).

3. **Quarantine TTL** — `UpstreamGone` quarantine should auto-clear
   if upstream comes back. Re-detection on each tick handles this;
   no special TTL needed.

## 10. Canonical alignment with pangea-operator (2026-05-28 review)

After pulling `pangea-operator` and reading its reconciliation
primitives, the SAFE-CONVERGENCE design adopts these canonical
patterns rather than inventing parallel ones:

### MAPE-K spine

Per `pangea-operator/docs/design/0005-autonomic-convergence-on-magma.md`,
every typed pleme-io reconciler is shaped as a MAPE-K loop:

| Stage | In tend |
|---|---|
| **Monitor** | watch workspace config + `git status`/`git ls-remote` per repo |
| **Analyze** | `derive_from_receipt` + `classify_pull_failure` → typed `DriftEvent` |
| **Plan** | `ReactionPolicy` matrix (cascade per-repo → per-workspace → fleet default) |
| **Execute** | `RemediationAction` via typed `shigoto::Job` |
| **Knowledge** | `DriftSink` (JSONL audit) + future `OutcomeChain` BLAKE3 attestation |

This is also the "edge-triggered (real change) + level-triggered
(periodic resync, anti-entropy)" hybrid the operator uses. Tend's
daemon interval is the level-trigger; future fs/git/webhook signals
are the edge-trigger.

### SettlingOutcome — adopt verbatim

`pangea-operator/src/controller/settling.rs` defines:

```rust
pub enum SettlingOutcome {
    Settled,
    Progressing { cycles: u32 },
    StuckByFingerprint { cycles, fingerprint, stuck_addresses },  // ← KEY
    StuckByCount { cycles, stuck_addresses },
}
```

The `StuckByFingerprint` class catches "we're cycling but the diff is
identical every time" — the EXACT pattern observed in 2026-05-28 Loop 3
(`argocd-akeyless-plugin: NoUpstream` failing identically across 3
daemon cycles, no recovery attempt). Tend's reconcile-receipt should
fingerprint its DriftEvent set + carry that through the daemon loop;
detection of repeating fingerprint promotes a `NoUpstream` event from
plain Escalate to `StuckByFingerprint` and triggers a louder alert.

### EffectiveReactivePolicy cascade — proven shape

`pangea-operator/src/controller/reactive.rs` already implements the
"cascade levels (innermost wins per field)" pattern across
gem → workspace → template. Tend adopts: repo-override →
workspace-policy → fleet-default, innermost wins per `DriftEvent`
class. The `ReactivePolicy` struct shape (with `Option`-per-field +
hard defaults + `resolve` merging) is directly portable.

### Typed errors with retry intent

`pangea-operator/src/controller/error_policy.rs` lifts a shared
helper after 13 controllers drifted on their hand-rolled error
callbacks. Two backoff shapes — `Fixed(d)` and
`Tiered { retryable, non_retryable }` — driven by an
`Error::is_retryable()` predicate. Tend's `Reaction::AutoAct` should
similarly classify each `RemediationAction` as retryable vs
non-retryable; `tiered_backoff(action.is_retryable())` is the
shared call site.

### Lyapunov-style stability — hysteresis

Pangea-operator's design doc 0005 §3 names this: "converge
monotonically, never oscillate → backoff + hysteresis so it never
flaps on transient drift." For SAFE-CONVERGENCE: if tend just
applied `AutoAct(AbortRebase)` on a repo and the SAME drift event
re-emerges within N cycles, escalate instead of re-acting. Prevents
oscillation when the auto-action's pre-condition somehow re-arises.

### Bounded reconcile workers

Pangea-operator: `DEFAULT_RECONCILE_WORKERS = 4`, env-overridable,
clamped to `[1, 32]`. Tend already has `--max-inflight 16`; the
extracted-trait + clamp pattern is the same shape.

### Implementation-shape consequences

The original M1-M6 milestones from this doc map cleanly:

| M | Maps to pangea-operator primitive |
|---|---|
| M1 typed DriftEvent + Reaction | `crd/*.rs` typed CR + `controller/reactive.rs` Escalation enum |
| M2 DriftDetector trait | per-controller `derive_*` functions in `controller/*.rs` |
| M3 ReactionPolicy + cascade | `controller/reactive.rs::EffectiveReactivePolicy::resolve` |
| M4 Wire into `tend reconcile` | `controller::reconciler::ReconcileAction` |
| M5 Tend daemon auto-recover | `kube::runtime::Controller` event loop |
| M6 `tend report --convergence` | `controller/status.rs::status_patch` |

The substrate already proved the pattern at fleet scale (the live
pangea-operator on rio runs ~14 typed controllers under this shape).
Tend's M1-M6 is extending the same proven shape to the workspace
layer — no architectural innovation, just lifting + adapting.

## 11. The pin chain: stale pins converge by a gated ladder (2026-12-15)

A library retires a word; a consumer's `Bluefile.lock` still pins the library's
old head, which used it; every node's build breaks (2026-12-15, kyohi: about
23 h). `src/pin_chain.rs` converges that state.

| Rung | Action | Gate | On green |
|---|---|---|---|
| L0 | `blue lock .` / `cargo update -p` | `blue test --stage ci .`, `nix flake check` | commit, push with regate |
| L1 | L0, then `blue check --fix` per `.b` file | same | commit, push with regate |
| L2 | work order spooled for the factory | none | held |
| L3 | the spool cannot be written | none | held |

The writer is one seat (`daemon.lock_writes`, plo) in `system-build.slice`.
A `stale-pin` is a held consumer whose HEAD is red; its count is a ratchet in
`tend drift report`. The fixture `pin_chain::tests` replays the kyohi chain.

## 12. A lock commit is reproducible, and the bootstrap trap (2026-12-15)

```mermaid
flowchart LR
  P[parent flake.lock] --> U["nix flake update a b<br/>(names from the message)"]
  N[commit flake.nix] --> U
  U --> R[reproduced lock]
  C[committed lock] --> J{root inputs the message<br/>does not name equal?}
  R --> J
  J -- yes --> OK[push]
  J -- no --> NO["refused: run tend relock"]
```

**Invariant.** A `flake.lock` commit is its parent's lock plus the update its
message names (`nix flake update a b`, names end at the first `;` or `(`).

| Piece | Where | What |
|---|---|---|
| judge | nix `lib/flake-gate/backwards.b` (pre-push) | cheap: unnamed root inputs equal the parent's; on a miss, runs the named update and compares |
| repair | `tend relock [<repo>] [--commit <sha>] [--dry-run]` (`src/relock.rs`) | replays the push range; each lock commit becomes the reproduction |
| writers | `flake::lock_commit_message` | the chain, the watch auto-commit and the refresh default all write `flake.lock: nix flake update …` |
| off | `FLAKE_GATE_RELOCK_OFF=1` | turns the second rule off; any other value is refused |

Receipt: a lock commit written on an older base was rebased onto `origin/main`
and carried the old base's whole lock blob; 39 inputs moved back. The repair by
hand (drop the blob, rerun the named update, recommit) is `tend relock`.

**The bootstrap trap.** tend's lock chain reaches plo only through a rebuild
of plo's system closure, and that rebuild needs a good lock. A broken lock
therefore disables its own repair: the chain that would heal the lock cannot
be deployed until the lock is healed.

| | Today | Proposed (not built) |
|---|---|---|
| chain runs from | the system closure (`services.tend`) | tend's own flake output, `nix run github:pleme-io/tend#tend -- flake-update` |
| depends on the nix lock | ✅ yes | ➖ no |
| a broken nix lock | ❌ stops the repair | ✅ the repair still runs |

The rule is the enjulho floor: a component may own only what it can rebuild
without itself. The lock healer therefore must not ride the lock it heals.
The smallest fix: the plo unit's `ExecStart` resolves tend from its flake
(a pinned `github:pleme-io/tend` ref, fetched at start), not from the system
closure; the closure keeps the unit and the timer, never the binary.

## 13. References

- 2026-05-28 incident memory: `incident_pleme_io_mass_rebase_wedge_2026_05_28.md`
- Existing tend M5/M6: `src/jobs/reactions.rs` (typed
  `PullFailed+no-such-ref → FetchRepoJob` reaction) + `src/drift.rs`
  (typed DriftEvent enum + three DriftSinks)
- Pangea-operator design doc: `pangea-operator/docs/design/0005-autonomic-convergence-on-magma.md`
- Pangea-operator reactive policy: `pangea-operator/src/controller/reactive.rs`
- Pangea-operator settling tracker: `pangea-operator/src/controller/settling.rs`
- Pangea-operator error policy: `pangea-operator/src/controller/error_policy.rs`
- shigoto: `pleme-io/shigoto`
