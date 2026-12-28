use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use shikumi::github::GithubAuth;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AiTaskConfig {
    pub name: String,
    pub schedule: String,
    pub model: String,
    pub prompt: String,
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default = "default_retries")]
    pub retries: u32,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

fn default_retries() -> u32 {
    3
}

fn default_timeout() -> u64 {
    120
}

/// tend's whole configuration — the one shape every source folds into.
///
/// Resolved ONLY through [`crate::config_layers::ConfigLoader`], which folds,
/// lowest first: the computed tiers ([`shikumi::TieredConfig`] below) → the
/// discovered file (`$TEND_CONFIG`, else `<config>/tend/tend.yaml`, else the
/// legacy `<config>/tend/config.yaml`) → each `--config FILE` → `TEND_*`
/// env (`__` nests; only keys that name a field here) → the subcommand's
/// typed flags → each `--set PATH=VALUE`. Maps merge per key; scalars and
/// lists replace. An unknown or ill-typed key is refused naming the layer
/// that wrote it.
///
/// The JSON Schema of this type is committed at
/// `schema/tend-config.schema.json` (golden-tested) and exported from the
/// flake as `lib.configSchema`, so the home-manager options are generated
/// from it rather than restated.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Config {
    /// The workspaces tend manages: one per forge org/user and base directory.
    #[serde(default)]
    pub workspaces: Vec<Workspace>,
    /// Where tend's GitHub credential comes from: an ordered list of
    /// sources, the first that yields a token wins. Every GitHub caller in
    /// tend (discovery, clone, REST, nix `access-tokens`) resolves through
    /// this one list. Default: `TEND_GITHUB_TOKEN`, `GITHUB_TOKEN`,
    /// `GH_TOKEN`, `gh auth token`, `~/.config/github/token`.
    #[serde(default)]
    pub github_auth: GithubAuthSources,
    /// How tend reads GitHub state that has a quota-free path: HEAD and
    /// latest tag over `git ls-remote` (`refs: git`, the default) or over
    /// the REST API (`refs: api`, the off variant).
    #[serde(default)]
    pub github_reads: crate::git_refs::GithubReadsConfig,
    /// Concurrency of the repo reconcile (`git pull`), shared by `tend
    /// daemon`, `tend reconcile` and `tend pressure`.
    #[serde(default)]
    pub reconcile: ReconcileConfig,
    /// `tend daemon` — the reconciler loop.
    #[serde(default)]
    pub daemon: DaemonConfig,
    /// `tend flake-update-daemon` — the flake.lock propagation loop.
    #[serde(default)]
    pub flake_update_daemon: FlakeUpdateDaemonConfig,
    /// How a flake-update plan runs: per-kind concurrency and deadlines, shared by `tend flake-update` and the daemons' stale-flake-lock remedy.
    #[serde(default)]
    pub flake_flow: FlakeFlowConfig,
    /// `tend prebuild` / `tend prebuild-daemon` — build every workspace
    /// flake and fill the binary caches.
    #[serde(default)]
    pub prebuild: PrebuildConfig,
    /// Host resource hygiene read by `tend status` and the daemon.
    #[serde(default)]
    pub host_health: HostHealthConfig,
    /// Bounds on local cargo `target/` directories -- see
    /// `src/cargo_target.rs`. Absent means disabled.
    #[serde(default)]
    pub cargo_target: crate::cargo_target::CargoTargetConfig,
    #[serde(default)]
    pub disk: crate::disk::DiskConfig,
    #[serde(default)]
    pub drift: crate::drift_sentinel::DriftConfig,
    /// The status snapshot `tend hook session-start` reads.
    #[serde(default)]
    pub status_snapshot: crate::scan::StatusSnapshotConfig,
    /// Lingering `wip/<domain-slug>` branches on origin, read from each
    /// repo's last fetch and reported by `tend hook session-start`, `tend
    /// status` and the `tend_wip` MCP tool. A warning, never a block.
    #[serde(default)]
    pub wip: crate::wip::WipConfig,
    #[serde(default)]
    pub sprawl: crate::sprawl::SprawlConfig,
    #[serde(default)]
    pub scratchpad: crate::scratchpad::ScratchpadConfig,
}

/// The `github_auth:` list — shikumi [`GithubAuth`] sources tried in order.
///
/// ── ★ WHY A LIST AND NOT ONE `GithubAuth` ──────────────────────────────
/// `GithubAuth` is a sum type serialized as a one-key map (`{token: …}`,
/// `{chain: […]}`). shikumi's fold merges MAPS per key and replaces LISTS,
/// so a single-`GithubAuth` field defaulting to `{chain: […]}` would turn a
/// file's `github_auth: {token: …}` into `{chain: […], token: …}` — two
/// keys, a parse error — and no layer could ever replace the default. As a
/// list, every layer's `github_auth` replaces the one below it whole, which
/// is the only sound merge for a choice of credential. A single source map
/// (`github_auth: {app: …}`, `{chain: […]}`) is still accepted and read as
/// a one-element list.
#[derive(Debug, Clone)]
pub struct GithubAuthSources(pub Vec<GithubAuth>);

impl Default for GithubAuthSources {
    /// shikumi's default chain for tend, flattened to its elements.
    fn default() -> Self {
        match GithubAuth::default_chain("tend") {
            GithubAuth::Chain(items) => Self(items),
            other => Self(vec![other]),
        }
    }
}

impl Serialize for GithubAuthSources {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(s)
    }
}

impl<'de> Deserialize<'de> for GithubAuthSources {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = GithubAuthSources;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a list of GitHub auth sources (or one source map)")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<Self::Value, A::Error> {
                Vec::<GithubAuth>::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))
                    .map(GithubAuthSources)
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                GithubAuth::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(|one| GithubAuthSources(vec![one]))
            }
        }
        d.deserialize_any(Visitor)
    }
}

impl schemars::JsonSchema for GithubAuthSources {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "GithubAuthSources".into()
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let item = generator.subschema_for::<GithubAuth>();
        let default = serde_json::to_value(Self::default()).unwrap_or_default();
        schemars::json_schema!({
            "description": "GitHub auth sources, tried in order; the first that yields a token wins.",
            "type": "array",
            "items": item,
            "default": default,
        })
    }
}

/// Concurrency of the repo reconcile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ReconcileConfig {
    /// Maximum concurrent `git pull` processes per workspace (the shigoto
    /// budget for `tend.pull-repo`). The host-pressure gate may lower it for
    /// a cycle; it never raises it.
    pub max_inflight: u32,
}

impl Default for ReconcileConfig {
    fn default() -> Self {
        Self {
            max_inflight: crate::reconcile::DEFAULT_MAX_INFLIGHT_PULL,
        }
    }
}

/// `tend daemon` — sync + pull + watch on an interval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct DaemonConfig {
    /// Seconds between cycles. Re-read every cycle, like the rest of the
    /// config, so an edit takes effect without a restart.
    pub interval: u64,
    /// Fast-forward clean repos every cycle (`git pull --ff-only`). Implies
    /// fetch. The reconciler behavior.
    pub pull: bool,
    /// Plain `git fetch --all --prune` each cycle. Only takes effect when
    /// `pull` is false (pull already fetches).
    pub fetch: bool,
    /// Suppress per-repo output.
    pub quiet: bool,
    /// Exponential backoff with jitter for a remote whose fetch failed.
    pub fetch_backoff: crate::backoff::FetchBackoffConfig,
    /// A clean clone whose branch diverged from its upstream: rebased, or its
    /// stale `flake.lock` bumps dropped, once it has sat diverged long enough.
    pub diverged: crate::diverged::DivergedConfig,
    /// A clone with uncommitted changes, behind its upstream: fast-forwarded
    /// beneath them once they have sat idle, when git can do so safely.
    pub dirty: crate::diverged::DirtyConfig,
    /// Push ahead-only default branches on this host, for workspaces that ask for it. Off: no workspace pushes ahead here.
    pub push_ahead: bool,
    /// Write flake.lock files from the cycle on this host: the stale-lock remedy, flake refresh and auto-propagation. Off: another host writes the locks.
    pub lock_writes: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            interval: 300,
            pull: true,
            fetch: true,
            quiet: false,
            fetch_backoff: crate::backoff::FetchBackoffConfig::default(),
            diverged: crate::diverged::DivergedConfig::default(),
            dirty: crate::diverged::DirtyConfig::default(),
            push_ahead: true,
            lock_writes: true,
        }
    }
}

/// `tend flake-update-daemon` — `flake-update --all` with backoff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct FlakeUpdateDaemonConfig {
    /// Sleep after a cycle that did work, seconds.
    pub min_interval: u64,
    /// Ceiling of the converged-cycle backoff, seconds.
    pub max_interval: u64,
    /// Suppress per-step output.
    pub quiet: bool,
    /// What a bumped lock must pass before it is committed and pushed.
    pub gate: FlakeGate,
    /// Deadline for one gate run, seconds.
    pub gate_timeout: u64,
    /// What a push the remote rejects as non-fast-forward does.
    pub on_push_reject: PushReject,
    /// Repos whose lock this daemon never writes, because another writer owns it.
    pub exclude: Vec<String>,
    /// A system slice every gate run is placed in, through `systemd-run`. None: the gate runs in tend's own cgroup.
    pub gate_slice: Option<String>,
    /// Run the gate with `--keep-going`, so one pass reports every failed derivation, grouped by owning input. Off: the gate stops at the first failure.
    pub gate_keep_going: bool,
}

impl Default for FlakeUpdateDaemonConfig {
    fn default() -> Self {
        Self {
            min_interval: 60,
            max_interval: 3600,
            quiet: false,
            gate: FlakeGate::default(),
            gate_timeout: 3600,
            on_push_reject: PushReject::default(),
            exclude: Vec::new(),
            gate_slice: None,
            gate_keep_going: true,
        }
    }
}

/// The budget of one kind of flake-update work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct KindBudget {
    /// Most steps doing this kind of work at once; pressure scales it down, never below 1. 0 is refused.
    pub max_concurrency: u32,
    /// Deadline of one subprocess of this kind, seconds. None: the caller's own (fetch 1800 for `nix flake update`; build: the gate timeout, 600 on the CLI).
    pub deadline: Option<u64>,
}

impl Default for KindBudget {
    fn default() -> Self {
        Self {
            max_concurrency: 1,
            deadline: None,
        }
    }
}

/// How a flake-update plan runs. The plan is a DAG; a step starts once every upstream step in the run settled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct FlakeFlowConfig {
    /// Fetch-bound work: clone, pull, `nix flake update`, `git push`.
    pub fetch: KindBudget,
    /// Build-bound work: the `nix flake check` gate.
    pub build: KindBudget,
    /// Scale each kind's concurrency down by host pressure (disk, fd, load). Off: the declared maxima stand.
    pub pressure_scaling: bool,
    /// Where every run writes its heartbeat (`ok` or `blocked` with each blocked step, its cause and fix). None: `~/.cache/tend/daemon/flake-update-beat.json`.
    pub beat_path: Option<std::path::PathBuf>,
}

impl Default for FlakeFlowConfig {
    fn default() -> Self {
        Self {
            fetch: KindBudget {
                max_concurrency: 4,
                deadline: None,
            },
            build: KindBudget {
                max_concurrency: 2,
                deadline: None,
            },
            pressure_scaling: true,
            beat_path: None,
        }
    }
}

/// The check a bumped `flake.lock` must pass before tend commits it.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum FlakeGate {
    /// `nix flake check --no-build`: the lock evaluates.
    #[default]
    Eval,
    /// `nix flake check`: the repo's own checks build against the lock.
    Build,
}

/// A lock commit whose push the remote rejected because main moved.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum PushReject {
    /// Rebase the commit onto the new main and push it once more.
    #[default]
    Rebase,
    /// Drop the commit; the next cycle bumps and gates on the new main.
    Regate,
}

/// Probing the Attic server before each prebuild cycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct AtticProbeConfig {
    /// Probe `attic_url` before each cycle and back off while it is down.
    /// Effective only when `attic_url` is set.
    pub enable: bool,
    /// Floor of the unreachable backoff, seconds.
    pub min_interval: u64,
    /// Ceiling of the unreachable backoff, seconds.
    pub max_interval: u64,
    /// Per-probe HTTP timeout, seconds.
    pub timeout: u64,
}

impl Default for AtticProbeConfig {
    fn default() -> Self {
        Self {
            enable: true,
            min_interval: 60,
            max_interval: 1800,
            timeout: 5,
        }
    }
}

/// Host-level (not per-workspace) resource-hygiene knobs read by
/// `tend status` -- see `src/host_health.rs`. Absent from a config file
/// entirely, or with any field omitted, falls back to the defaults below.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HostHealthConfig {
    /// Binary name fragments known to leave orphaned (PPID==1) processes
    /// behind under some failure mode -- extend as new patterns are found
    /// on the fleet. Default: `["frost"]` (the confirmed 2026-07-12 case).
    #[serde(default = "default_watched_commands")]
    pub watched_commands: Vec<String>,
    /// Fraction of `kern.maxfiles` (0.0-1.0) at which `tend status` warns
    /// about system-wide fd pressure, independent of any specific process.
    /// Default 0.5 -- the actual 2026-07-12 incident hit ~0.99997, so this
    /// gives a wide lead-time margin before the kernel table actually fills.
    #[serde(default = "default_fd_pressure_threshold")]
    pub fd_pressure_threshold: f64,
    /// Whether `tend status` SIGKILLs confirmed orphans it finds (PPID==1
    /// AND name-matched against `watched_commands`) rather than only
    /// reporting them. Default true: this match is narrow enough (no
    /// owning session exists any more) that killing it is a return to
    /// baseline, not an interruption of anything live. `--no-fix` at the
    /// CLI overrides this off for a single invocation.
    #[serde(default = "default_host_health_fix")]
    pub fix: bool,
    /// How old (seconds) an orphaned `.git/index.lock` must be before
    /// `tend status` will reap it. A real git operation holds its lock for
    /// milliseconds, so the default 120 is ~3 orders of magnitude of slack
    /// -- generous on purpose, since reaping a live lock corrupts an index
    /// while waiting one more pass costs nothing.
    #[serde(default = "default_stale_lock_min_age_secs")]
    pub stale_lock_min_age_secs: u64,
    /// Whether the agent session-start hook reports host pressure (free disk
    /// against tend's own throttle and halt floors) when the verdict is not
    /// proceed. Default true.
    #[serde(default = "default_true")]
    pub report_pressure: bool,
    /// Whether the session-start hook says so when the daemon's status
    /// snapshot is missing or older than its own max age, which means the
    /// daemon is not running. Default true.
    #[serde(default = "default_true")]
    pub report_daemon: bool,
}

impl Default for HostHealthConfig {
    fn default() -> Self {
        Self {
            watched_commands: default_watched_commands(),
            fd_pressure_threshold: default_fd_pressure_threshold(),
            fix: true,
            stale_lock_min_age_secs: default_stale_lock_min_age_secs(),
            report_pressure: default_true(),
            report_daemon: default_true(),
        }
    }
}

fn default_watched_commands() -> Vec<String> {
    vec!["frost".to_string()]
}

fn default_fd_pressure_threshold() -> f64 {
    0.5
}

fn default_host_health_fix() -> bool {
    true
}

fn default_stale_lock_min_age_secs() -> u64 {
    120
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Workspace {
    pub name: String,
    #[serde(default = "default_provider")]
    pub provider: String,
    pub base_dir: String,
    #[serde(default = "default_clone_method")]
    pub clone_method: CloneMethod,
    #[serde(default)]
    pub discover: bool,
    /// Whether tend tracks REPOSITORIES in this workspace at all.
    ///
    /// ── ★ WHY THIS IS NOT `discover = false` ────────────────────────────
    /// `discover` only turns off the forge API call. A workspace with
    /// `discover = false` and no `extra_repos` still gets its `base_dir`
    /// scanned, and every directory found there is reported `unknown` —
    /// which is correct behaviour (that is drift: a repo on disk that
    /// config does not declare) and completely wrong as an ANSWER when the
    /// operator's intent is "this org is not mine to track".
    ///
    /// Measured 2026-09-05: `akeylesslabs` holds 138 directories on the
    /// operator's disk. Turning discovery off there traded one 403 warning
    /// for 138 `unknown` rows in every `tend status` — noise for noise, and
    /// the second kind is worse because it is indistinguishable from real
    /// drift in the workspaces that ARE ours.
    ///
    /// This is the workspace-level opt-out tend did not have: the only
    /// selection available was the CLI's `--workspace <name>`, which is a
    /// per-invocation filter and cannot express a standing intent.
    ///
    /// ── ★ WHAT IT DOES *NOT* TURN OFF ───────────────────────────────────
    /// The `watch` config keeps running. That distinction is the whole
    /// reason this is a flag rather than deleting the workspace entry:
    /// `akeylesslabs` carries the `akeyless-openapi-spec` file-watch that
    /// feeds `iac-forge`, and that is load-bearing. "Do not track its
    /// repos" and "do not watch its files" are different intents, and
    /// collapsing them would force an operator to give up a working
    /// pipeline to silence a listing.
    #[serde(default = "default_track_repos")]
    pub track_repos: bool,
    #[serde(default)]
    pub org: Option<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub extra_repos: Vec<String>,
    #[serde(default)]
    pub flake_deps: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub watch: Option<WatchConfig>,
    #[serde(default)]
    pub ai_tasks: Vec<AiTaskConfig>,
    /// LEGACY. The runtime reads only the top-level `prebuild:` section; the
    /// loader hoists the first workspace's block there when a file has no
    /// top-level one (see [`PrebuildConfig`]). Still parsed, so existing
    /// files keep loading; write new settings at the top level.
    #[serde(default)]
    pub prebuild: Option<PrebuildConfig>,
    #[serde(default)]
    pub push_policy: PushPolicy,
    #[serde(default)]
    pub pr_skill: Option<String>,
    #[serde(default)]
    pub push_ahead: bool,
    #[serde(default)]
    pub conditions: crate::conditions::ConditionsConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_auth: Option<GithubAuthSources>,
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum PushPolicy {
    #[default]
    Main,
    Pr,
}

/// The prebuild run: what `tend prebuild` builds and where it pushes, and
/// how `tend prebuild-daemon` paces itself.
///
/// This is the TOP-LEVEL `prebuild:` section, and the only one the runtime
/// reads. Every `tend prebuild[-daemon]` flag is a partial over it, so a flag
/// beats every file. The daemon re-resolves it each cycle (and a file edit
/// wakes the daemon), so an edit propagates without a restart.
///
/// ── ★ THE LEGACY PER-WORKSPACE `prebuild:` BLOCK ───────────────────────
/// `workspaces[].prebuild` predates this section. It was never per
/// workspace at runtime: the first workspace carrying one overrode the
/// CLI's packages/systems/repro/caches for the WHOLE cycle (YAML beating the
/// command line), and its max_inflight/attic fields were printed but never
/// applied. The loader now hoists that first block to the top-level
/// `prebuild:` of the same file when the file has none — same slot, so a
/// flag beats it as it beats any file value. See
/// [`crate::config_layers::hoist_legacy_prebuild`].
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct PrebuildConfig {
    /// Minimum sleep between daemon cycles (seconds). Resets after any work.
    pub min_interval: u64,
    /// Maximum sleep when converged (seconds). Caps the exponential
    /// backoff growth.
    pub max_interval: u64,
    /// Max concurrent `nix build` invocations.
    pub max_inflight: usize,
    /// Suppress per-repo log lines (the audit log is still written).
    pub quiet: bool,
    /// Attic cache name to push closures to. `None` = build-only mode.
    pub attic_cache: Option<String>,
    /// Attic server alias for `attic login`.
    pub attic_server: Option<String>,
    /// Attic server URL. Also the reachability probe's target.
    pub attic_url: Option<String>,
    /// SOPS-managed Attic JWT token file path.
    pub attic_token_file: Option<String>,
    /// Reachability probe of `attic_url` (daemon only).
    pub probe: AtticProbeConfig,

    // ── Cache-fill extensions (multi-cache, multi-package) ──────────
    /// Which flake outputs to build: `"all"` (every
    /// `packages.${system}.*` — the fill default), `"default"`, or a
    /// comma-separated allow-list (`"mado,tear"`). Parsed by
    /// [`crate::prebuild_cache::PackageSelector::parse`].
    pub packages: String,
    /// Target systems to build for. Empty ⇒ this host's native system
    /// only (no remote-builder fan-out unless the operator opts in by
    /// listing extra triples like `x86_64-linux`).
    pub systems: Vec<String>,
    /// Reproducibility policy before pushing to a trusted cache:
    /// `"trusting"` (fast) or `"verify"` (build-and-compare; never
    /// pushes a non-reproducible artifact — the anti-poison gate).
    /// Parsed by [`crate::prebuild_cache::ReproPolicy::parse`].
    pub repro: String,
    /// Many caches. Each produced closure fans out to every enabled
    /// target. When empty, the single `attic_*` quartet above is
    /// promoted to a one-element list.
    pub caches: Vec<CacheTargetConfig>,
}

impl Default for PrebuildConfig {
    fn default() -> Self {
        Self {
            min_interval: default_prebuild_min_interval(),
            max_interval: default_prebuild_max_interval(),
            max_inflight: default_prebuild_max_inflight(),
            quiet: false,
            attic_cache: None,
            attic_server: Some(DEFAULT_ATTIC_SERVER.to_string()),
            attic_url: None,
            attic_token_file: None,
            probe: AtticProbeConfig::default(),
            packages: default_prebuild_packages(),
            systems: Vec::new(),
            repro: "trusting".to_string(),
            caches: Vec::new(),
        }
    }
}

/// The `attic login` alias used when none is configured.
pub const DEFAULT_ATTIC_SERVER: &str = "nexus";

/// One push destination in the multi-cache `caches:` list.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CacheTargetConfig {
    /// Which protocol this destination speaks (`attic` | `sui`).
    /// Absent ⇒ `attic`, so every existing `caches:` block keeps working.
    #[serde(default)]
    pub backend: crate::prebuild_cache::CacheBackend,
    /// atticd cache name (e.g. `nexus`). Attic-only — a `sui` target is
    /// addressed by `url` alone.
    #[serde(default)]
    pub cache: String,
    /// Server alias for `attic login`.
    pub server: String,
    /// Server root URL (e.g. `http://rio:8080/`).
    pub url: String,
    /// SOPS-managed JWT token file path.
    pub token_file: String,
    /// Disable without deleting. Defaults to true.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl CacheTargetConfig {
    /// Lower to the runtime [`crate::prebuild_cache::CacheTarget`].
    #[must_use]
    pub fn to_target(&self) -> crate::prebuild_cache::CacheTarget {
        crate::prebuild_cache::CacheTarget {
            backend: self.backend,
            cache_name: self.cache.clone(),
            server_name: self.server.clone(),
            server_url: self.url.clone(),
            token_file: self.token_file.clone(),
            enabled: self.enabled,
        }
    }
}

fn default_prebuild_packages() -> String {
    "all".to_string()
}

fn default_prebuild_min_interval() -> u64 {
    120
}

fn default_prebuild_max_interval() -> u64 {
    3600
}

fn default_prebuild_max_inflight() -> usize {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WatchConfig {
    /// Enable watch for this workspace
    #[serde(default)]
    pub enable: bool,
    /// Path to matrix.toml file to append entries to
    pub matrix_file: Option<String>,
    /// Run `akeyless-matrix certify` after appending pending entries
    #[serde(default)]
    pub auto_certify: bool,
    /// Auto commit+push all changes (matrix.toml + generated files)
    #[serde(default)]
    pub auto_commit: bool,
    /// Run `tend flake-update --changed <repo>` to propagate to dependent flakes
    #[serde(default)]
    pub auto_propagate: Option<String>,
    /// Post-hooks to run after watch cycle steps
    #[serde(default)]
    pub post_hooks: Vec<PostHook>,
    /// File watches: monitor specific files in GitHub repos for content changes
    #[serde(default)]
    pub file_watches: Vec<FileWatch>,
    /// Flake input watches: monitor flake.lock inputs against upstream for staleness
    #[serde(default)]
    pub flake_input_watches: Vec<FlakeInputWatch>,
    /// Flake refresh: periodically run `nix flake update` on all repos with flake.nix
    #[serde(default)]
    pub flake_refresh: Option<FlakeRefreshConfig>,
    /// Nix audit: run nix-audit convergence loop in daemon cycle
    #[serde(default)]
    pub nix_audit: Option<NixAuditConfig>,
    /// CI hygiene — tend's little tree trimmer for GitHub Actions queues.
    /// When enabled, the daemon (or the one-shot `tend ci-trim` command)
    /// scans workflow runs across the workspace's repos and cancels
    /// duplicate queued runs on the same tag/branch. Opt-in per workspace.
    #[serde(default)]
    pub ci_hygiene: Option<CiHygieneConfig>,
    /// Release swarm — apply the canonical `rust-tool-public-release`
    /// workflow across eligible Rust repos in this workspace's org.
    /// DENY by default at both the org level AND per-repo level —
    /// nothing is applied unless BOTH flags are explicitly `true`.
    /// See `src/release_swarm.rs` for policy + apply logic.
    #[serde(default)]
    pub release_swarm: Option<crate::release_swarm::OrgReleaseSwarmConfig>,
}

/// Per-workspace CI hygiene configuration. See `src/ci_trim.rs` for the
/// pure trim policy. When `enable: true`, the runner lists recent
/// workflow runs for each repo in the workspace + applies the policy.
///
/// Safe default: `auto_cancel_duplicate_queued: true` but `enable:
/// false` at the top level — the feature ships off-by-default and
/// each workspace opts in.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CiHygieneConfig {
    /// Enable CI hygiene for this workspace.
    #[serde(default)]
    pub enable: bool,
    /// Auto-cancel duplicate queued runs (older ones, keeping the
    /// newest). Default true when `enable: true`. Set false to
    /// observe + log only (the dry-run equivalent at config level).
    #[serde(default = "default_true")]
    pub auto_cancel_duplicate_queued: bool,
    /// Max number of recent workflow runs per repo to inspect each
    /// pass. Higher = more thorough but more API calls. Default 50.
    #[serde(default = "default_recent_run_limit")]
    pub recent_run_limit: u32,
    /// Optional allowlist of repo names. When set, only these repos
    /// (within the workspace's org) are scanned. When unset, every
    /// discovered repo in the org is scanned.
    #[serde(default)]
    pub repo_filter: Option<Vec<String>>,
    /// Alert after a queued run has been stuck for N minutes without
    /// allocation (observability; does not auto-cancel). Default 30.
    #[serde(default = "default_stale_queue_minutes")]
    pub stale_queue_alert_minutes: u32,
}

fn default_recent_run_limit() -> u32 {
    50
}

fn default_stale_queue_minutes() -> u32 {
    30
}

/// Configuration for nix-audit integration in the tend daemon.
///
/// When enabled, the daemon runs `nix-audit check --all` after the watch cycle,
/// optionally auto-fixes violations and propagates fixes across the flake graph.
/// Results are tracked in a convergence database for trend analysis.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NixAuditConfig {
    /// Enable nix-audit integration in daemon cycle
    #[serde(default)]
    pub enable: bool,
    /// Path to convergence.db (default: ~/.local/share/nix-audit/convergence.db)
    #[serde(default)]
    pub db_path: Option<String>,
    /// Run `nix-audit fix --all --commit` when violations found
    #[serde(default)]
    pub auto_fix: bool,
    /// Trigger `tend flake-update` propagation after fixes
    #[serde(default)]
    pub auto_propagate: bool,
    /// Post-hooks with new triggers: "after_audit", "on_violation", "on_convergence"
    #[serde(default)]
    pub post_hooks: Vec<PostHook>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FileWatch {
    /// Human-readable name for this watch
    pub name: String,
    /// GitHub org/owner
    pub org: String,
    /// GitHub repo name
    pub repo: String,
    /// File path within the repo
    pub path: String,
    /// Local directory to download the file to (versioned: {download_to}/{sha[..12]}.{ext})
    #[serde(default)]
    pub download_to: Option<String>,
    /// Hooks to run when the file content changes
    #[serde(default)]
    pub post_hooks: Vec<PostHook>,
    #[serde(default)]
    pub fetch: FileFetch,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum FileFetch {
    #[default]
    Api,
    Public,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PostHook {
    /// When to trigger: "after_certify", "after_commit", "after_propagate", "after_all"
    pub trigger: String,
    /// Shell command to run
    pub command: String,
    /// Arguments (supports $VERSION, $REPO, $REV, $MATRIX_FILE placeholders)
    #[serde(default)]
    pub args: Vec<String>,
    /// Working directory (supports ~ expansion)
    #[serde(default)]
    pub working_dir: Option<String>,
    /// Continue if this hook fails
    #[serde(default)]
    pub continue_on_error: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FlakeInputWatch {
    /// Human-readable name for this watch
    pub name: String,
    /// Local repo (relative to workspace base_dir) whose flake.lock to check
    pub repo: String,
    /// Flake input name in flake.lock
    pub input: String,
    /// "owner/repo" on GitHub — derived from flake.lock if omitted
    #[serde(default)]
    pub upstream: Option<String>,
    /// Watch mode: compare HEAD SHA (commits) or latest tag (tags)
    #[serde(default = "default_flake_input_mode")]
    pub mode: FlakeInputMode,
    /// Run `nix flake update <input>` when stale
    #[serde(default)]
    pub auto_update: bool,
    /// Commit + push flake.lock after update
    #[serde(default)]
    pub auto_commit: bool,
    /// Run `tend flake-update --changed <repo>` to propagate. `false` is
    /// accepted as "no" — blackmatter's module renders it as a bool.
    #[serde(default, deserialize_with = "opt_string_or_false")]
    pub auto_propagate: Option<String>,
    /// Hooks to run when staleness is detected
    #[serde(default)]
    pub post_hooks: Vec<PostHook>,
    /// Bump this input on its own clock, beside the cycle, so a long cycle never delays it.
    #[serde(default)]
    pub lane: InputLane,
}

/// A lock bump that runs beside the reconcile cycle, in a clone tend owns, on
/// the host that writes locks (`daemon.lock_writes`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct InputLane {
    /// Run the lane. On, the cycle only reports this input; the lane is its one writer.
    pub enable: bool,
    /// Seconds between two looks at upstream.
    pub interval: u64,
    /// Installables that must build from the bumped lock before it is pushed; an input name resolves through that lock (`claude-code#claude-code`).
    pub build: Vec<String>,
    /// Installables that must evaluate from the bumped lock before it is pushed, for systems this host cannot build.
    pub eval: Vec<String>,
    /// Deadline of one gate command, seconds.
    pub gate_timeout: u64,
    /// Bumps tried in one look when the branch moves under the push; each one is gated again.
    pub attempts: u32,
}

impl Default for InputLane {
    fn default() -> Self {
        Self {
            enable: false,
            interval: 600,
            build: Vec::new(),
            eval: Vec::new(),
            gate_timeout: 1800,
            attempts: 3,
        }
    }
}

impl Default for FlakeRefreshConfig {
    fn default() -> Self {
        Self {
            enable: false,
            interval: default_refresh_interval(),
            max_interval: default_max_interval(),
            branch: default_branch(),
            pull_before_update: true,
            update_command: default_update_command(),
            update_timeout: default_update_timeout(),
            commit_message: default_commit_message(),
            // Opt-in, matching the serde default above. Both had to change:
            // serde governs a config file that omits the key, this governs
            // a programmatically-constructed config, and leaving either at
            // `true` keeps an unverified writer on by default.
            auto_commit: false,
            auto_propagate: false,
            include: Vec::new(),
            exclude: Vec::new(),
            post_hooks: Vec::new(),
            staleness_check: true,
            gate: FlakeGate::Eval,
            gate_timeout: default_gate_timeout(),
            gate_slice: None,
            gate_keep_going: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FlakeRefreshConfig {
    /// Enable flake refresh for this workspace
    #[serde(default)]
    pub enable: bool,
    /// Base cooldown per repo in seconds (default: 3600 = 1 hour).
    /// Actual interval grows via adaptive backoff when no changes are found.
    #[serde(default = "default_refresh_interval")]
    pub interval: u64,
    /// Maximum cooldown per repo in seconds after adaptive backoff (default: 86400 = 24 hours)
    #[serde(default = "default_max_interval")]
    pub max_interval: u64,
    /// Required branch — repos not on this branch are skipped (default: "main")
    #[serde(default = "default_branch")]
    pub branch: String,
    /// Run `git pull origin <branch>` before updating (default: true)
    #[serde(default = "default_true")]
    pub pull_before_update: bool,
    /// Shell command to run for updating the flake lock (default: "nix flake update")
    #[serde(default = "default_update_command")]
    pub update_command: String,
    /// Timeout in seconds for the update command (default: 600 = 10 minutes)
    #[serde(default = "default_update_timeout")]
    pub update_timeout: u64,
    /// Commit message template — supports $REPO placeholder (default: "flake.lock: nix flake update", the form the nix pre-push gate reads its inputs from)
    #[serde(default = "default_commit_message")]
    pub commit_message: String,
    /// Commit and push after a successful update.
    ///
    /// ── ★ OPT-IN. A WRITE FLAG THAT DEFAULTS ON IS A WRITE NOBODY CHOSE ──
    /// This defaulted to true, so the minimal config anyone would write —
    /// `flake_refresh: {enable: true}` — silently enabled commit+push to
    /// main, through the one refresh path that had no verification gate at
    /// all. Every other write flag in WatchConfig (`auto_certify`,
    /// WatchConfig's own `auto_commit`) is `#[serde(default)]`; this was
    /// the outlier, and the asymmetry is what kept it invisible.
    #[serde(default)]
    pub auto_commit: bool,
    /// Trigger `tend flake-update --changed <repo>` after each committed repo
    #[serde(default)]
    pub auto_propagate: bool,
    /// Only refresh these repos (empty = all repos with flake.nix)
    #[serde(default)]
    pub include: Vec<String>,
    /// Skip these repos (applied after include, on top of workspace exclude)
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Post-hooks to run after each repo refresh (trigger: "after_refresh")
    #[serde(default)]
    pub post_hooks: Vec<PostHook>,
    /// Skip `nix flake update` when local git refs show no inputs are stale (default: true).
    /// Uses zero GitHub API calls — relies on `git fetch` already done by the daemon.
    #[serde(default = "default_true")]
    pub staleness_check: bool,
    /// What an updated lock must pass before it is committed: eval (`nix flake check --no-build`) or build (`nix flake check`).
    #[serde(default)]
    pub gate: FlakeGate,
    /// Deadline for one gate run, seconds (default: 3600).
    #[serde(default = "default_gate_timeout")]
    pub gate_timeout: u64,
    #[serde(skip)]
    #[schemars(skip)]
    pub gate_slice: Option<String>,
    /// Run the gate with `--keep-going`, so one pass reports every failed derivation (default: true).
    #[serde(default = "default_true")]
    pub gate_keep_going: bool,
}

fn default_gate_timeout() -> u64 {
    3600
}

fn default_refresh_interval() -> u64 {
    3600
}

fn default_max_interval() -> u64 {
    86400
}

fn default_branch() -> String {
    "main".to_string()
}

fn default_true() -> bool {
    true
}

fn default_update_command() -> String {
    "nix flake update".to_string()
}

fn default_update_timeout() -> u64 {
    600
}

fn default_commit_message() -> String {
    "flake.lock: nix flake update".to_string()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum FlakeInputMode {
    #[default]
    Commits,
    Tags,
}

impl std::fmt::Display for FlakeInputMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Commits => f.write_str("commits"),
            Self::Tags => f.write_str("tags"),
        }
    }
}

/// `Option<String>` that also takes `false` (→ `None`).
///
/// The blackmatter-tend module declares `flake_input_watches[].auto_propagate`
/// as a Nix bool and renders `false`. serde_yaml_ng read a YAML `false` into a
/// String as `"false"` — a repo name nobody has — so the old loader "worked"
/// by accident. shikumi's fold types values, so a bool reaches this field as
/// a bool. `true` names no repo and is refused.
fn opt_string_or_false<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Name(String),
        Flag(bool),
    }
    match Option::<Raw>::deserialize(d)? {
        None | Some(Raw::Flag(false)) => Ok(None),
        Some(Raw::Name(n)) => Ok(Some(n)),
        Some(Raw::Flag(true)) => Err(serde::de::Error::custom(
            "auto_propagate names the repo to propagate from (a string), or false",
        )),
    }
}

fn default_flake_input_mode() -> FlakeInputMode {
    FlakeInputMode::Commits
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum CloneMethod {
    #[default]
    Ssh,
    Https,
}

impl std::fmt::Display for CloneMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ssh => f.write_str("ssh"),
            Self::Https => f.write_str("https"),
        }
    }
}

fn default_provider() -> String {
    "github".to_string()
}

fn default_clone_method() -> CloneMethod {
    CloneMethod::Ssh
}

/// Tracking repos is the default: every workspace that existed before this
/// flag was added meant to be tracked, so absence must keep meaning yes.
const fn default_track_repos() -> bool {
    true
}

// ── shikumi::TieredConfig — prime directive ────────────────
//
// Every public tend Config struct impls TieredConfig so operators
// can request `tend config-show <tier>` + override via `TEND_TIER`
// env var. bare() = zero-opinion floor (empty strings, 0 numbers,
// false flags, empty collections); prescribed_default() = the
// curated tend defaults that ship (e.g. provider="github",
// clone_method=Ssh, interval=3600s).
//
// Sub-configs that derive Default already produce zero-opinion
// shapes (the curated defaults are applied via serde, not
// Default::default), so bare() delegates to Default for them.

impl shikumi::TieredConfig for Config {
    fn bare() -> Self {
        Self {
            workspaces: Vec::new(),
            github_auth: GithubAuthSources(Vec::new()),
            github_reads: crate::git_refs::GithubReadsConfig::default(),
            reconcile: ReconcileConfig { max_inflight: 1 },
            daemon: DaemonConfig {
                interval: 300,
                pull: false,
                fetch: false,
                quiet: false,
                fetch_backoff: crate::backoff::FetchBackoffConfig::default(),
                diverged: crate::diverged::DivergedConfig::default(),
                dirty: crate::diverged::DirtyConfig::default(),
                push_ahead: false,
                lock_writes: false,
            },
            flake_update_daemon: FlakeUpdateDaemonConfig::default(),
            flake_flow: FlakeFlowConfig::default(),
            prebuild: <PrebuildConfig as shikumi::TieredConfig>::bare(),
            host_health: HostHealthConfig::default(),
            cargo_target: crate::cargo_target::CargoTargetConfig::default(),
            disk: crate::disk::DiskConfig::default(),
            drift: crate::drift_sentinel::DriftConfig {
                enable: false,
                checks: std::collections::BTreeMap::new(),
                ..crate::drift_sentinel::DriftConfig::default()
            },
            status_snapshot: crate::scan::StatusSnapshotConfig {
                enable: false,
                ..crate::scan::StatusSnapshotConfig::default()
            },
            wip: crate::wip::WipConfig {
                enabled: false,
                ..crate::wip::WipConfig::default()
            },
            sprawl: crate::sprawl::SprawlConfig {
                enabled: false,
                ..crate::sprawl::SprawlConfig::default()
            },
            scratchpad: crate::scratchpad::ScratchpadConfig {
                enabled: false,
                ..crate::scratchpad::ScratchpadConfig::default()
            },
        }
    }
    /// What tend runs when a source says nothing — every daemon knob the
    /// launchd/systemd units used to spell as CLI defaults, and shikumi's
    /// default GitHub credential chain. `tend config-show --effective`
    /// starts from exactly this.
    fn prescribed_default() -> Self {
        Self {
            workspaces: Vec::new(),
            github_auth: GithubAuthSources::default(),
            github_reads: crate::git_refs::GithubReadsConfig::default(),
            reconcile: ReconcileConfig::default(),
            daemon: DaemonConfig::default(),
            flake_update_daemon: FlakeUpdateDaemonConfig::default(),
            flake_flow: FlakeFlowConfig::default(),
            prebuild: PrebuildConfig::default(),
            host_health: HostHealthConfig::default(),
            cargo_target: crate::cargo_target::CargoTargetConfig::default(),
            disk: crate::disk::DiskConfig::default(),
            drift: crate::drift_sentinel::DriftConfig::default(),
            status_snapshot: crate::scan::StatusSnapshotConfig::default(),
            wip: crate::wip::WipConfig::default(),
            sprawl: crate::sprawl::SprawlConfig::default(),
            scratchpad: crate::scratchpad::ScratchpadConfig::default(),
        }
    }
}

impl shikumi::TieredConfig for Workspace {
    fn bare() -> Self {
        Self {
            name: String::new(),
            provider: String::new(),
            base_dir: String::new(),
            clone_method: CloneMethod::default(),
            discover: false,
            // `bare` is the "nothing was declared" tier, so this mirrors
            // `discover`'s false rather than the prescribed default.
            track_repos: false,
            org: None,
            exclude: Vec::new(),
            extra_repos: Vec::new(),
            flake_deps: HashMap::new(),
            watch: None,
            ai_tasks: Vec::new(),
            prebuild: None,
            push_policy: PushPolicy::Main,
            pr_skill: None,
            push_ahead: false,
            conditions: crate::conditions::ConditionsConfig::off(),
            github_auth: None,
        }
    }
    fn prescribed_default() -> Self {
        Self {
            name: String::new(),
            provider: default_provider(),
            base_dir: String::new(),
            clone_method: default_clone_method(),
            discover: false,
            // Prescribed = what a workspace means when the operator writes
            // one and says nothing further: track it.
            track_repos: default_track_repos(),
            org: None,
            exclude: Vec::new(),
            extra_repos: Vec::new(),
            flake_deps: HashMap::new(),
            watch: None,
            ai_tasks: Vec::new(),
            prebuild: None,
            push_policy: PushPolicy::Main,
            pr_skill: None,
            push_ahead: false,
            conditions: crate::conditions::ConditionsConfig::default(),
            github_auth: None,
        }
    }
}

impl shikumi::TieredConfig for PrebuildConfig {
    fn bare() -> Self {
        // Floor: no work happens, no attic interaction.
        Self {
            min_interval: 0,
            max_interval: 0,
            max_inflight: 0,
            quiet: false,
            attic_cache: None,
            attic_server: None,
            attic_url: None,
            attic_token_file: None,
            probe: AtticProbeConfig {
                enable: false,
                min_interval: 0,
                max_interval: 0,
                timeout: 0,
            },
            packages: String::new(),
            systems: Vec::new(),
            repro: String::new(),
            caches: Vec::new(),
        }
    }
    fn prescribed_default() -> Self {
        Self::default()
    }
}

impl shikumi::TieredConfig for AiTaskConfig {
    fn bare() -> Self {
        Self {
            name: String::new(),
            schedule: String::new(),
            model: String::new(),
            prompt: String::new(),
            output: None,
            env: HashMap::new(),
            retries: 0,
            timeout_secs: 0,
        }
    }
    fn prescribed_default() -> Self {
        Self {
            name: String::new(),
            schedule: String::new(),
            model: String::new(),
            prompt: String::new(),
            output: None,
            env: HashMap::new(),
            retries: default_retries(),
            timeout_secs: default_timeout(),
        }
    }
}

impl shikumi::TieredConfig for WatchConfig {
    fn bare() -> Self {
        Self {
            enable: false,
            matrix_file: None,
            auto_certify: false,
            auto_commit: false,
            auto_propagate: None,
            post_hooks: Vec::new(),
            file_watches: Vec::new(),
            flake_input_watches: Vec::new(),
            flake_refresh: None,
            nix_audit: None,
            ci_hygiene: None,
            release_swarm: None,
        }
    }
    fn prescribed_default() -> Self {
        // Watch off by default — every watcher is opt-in per workspace.
        Self::bare()
    }
}

impl shikumi::TieredConfig for CiHygieneConfig {
    fn bare() -> Self {
        Self::default()
    }
    fn prescribed_default() -> Self {
        Self {
            enable: false,
            auto_cancel_duplicate_queued: default_true(),
            recent_run_limit: default_recent_run_limit(),
            repo_filter: None,
            stale_queue_alert_minutes: default_stale_queue_minutes(),
        }
    }
}

impl shikumi::TieredConfig for NixAuditConfig {
    fn bare() -> Self {
        Self::default()
    }
    fn prescribed_default() -> Self {
        Self::default()
    }
}

impl shikumi::TieredConfig for FlakeRefreshConfig {
    fn bare() -> Self {
        Self {
            enable: false,
            interval: 0,
            max_interval: 0,
            branch: String::new(),
            pull_before_update: false,
            update_command: String::new(),
            update_timeout: 0,
            commit_message: String::new(),
            auto_commit: false,
            auto_propagate: false,
            include: Vec::new(),
            exclude: Vec::new(),
            post_hooks: Vec::new(),
            staleness_check: false,
            gate: FlakeGate::Eval,
            gate_timeout: 0,
            gate_slice: None,
            gate_keep_going: false,
        }
    }
    fn prescribed_default() -> Self {
        Self::default()
    }
}

impl Config {
    pub(crate) fn scoped_github_auth(&self) -> Vec<(String, Vec<shikumi::github::GithubAuth>)> {
        self.workspaces
            .iter()
            .filter_map(|ws| {
                ws.github_auth.as_ref().map(|auth| {
                    (
                        ws.org.clone().unwrap_or_else(|| ws.name.clone()),
                        auth.0.clone(),
                    )
                })
            })
            .collect()
    }

    /// Resolve the config from exactly one file over the computed defaults
    /// — no discovery, no env, no flags. Strict: an unknown key is refused.
    ///
    /// This is NOT how tend loads its config at run time; that is
    /// [`crate::config_layers::ConfigLoader`]. It exists for callers that
    /// address one file on purpose (tests, fixtures), and it goes through
    /// the same shikumi fold — there is no second parser.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn load(path: &Path) -> Result<Self> {
        crate::config_layers::load_file(path)
    }

    /// Discover the default config file path using shikumi.
    ///
    /// Precedence:
    /// 1. `$TEND_CONFIG` environment variable
    /// 2. Standard shikumi paths: `$XDG_CONFIG_HOME/tend/tend.yaml`, `~/.config/tend/tend.yaml`, etc.
    /// 3. Legacy fallback: `~/.config/tend/config.yaml` (backward compat)
    #[must_use]
    pub fn default_path() -> PathBuf {
        use shikumi::{ConfigDiscovery, Format};

        // A blue declaration beside the YAML wins, unless TEND_CONFIG names a
        // file or TEND_CONFIG_BLUE=off (src/blue_config.rs).
        if std::env::var_os("TEND_CONFIG").is_none() && crate::blue_config::enabled() {
            let blue = Self::legacy_default_path(&crate::xdg::resolver())
                .with_file_name(crate::blue_config::FILE_NAME);
            if blue.is_file() {
                return blue;
            }
        }

        // Try shikumi discovery first (TEND_CONFIG env, then tend/tend.yaml, etc.)
        if let Ok(path) = ConfigDiscovery::new("tend")
            .env_override("TEND_CONFIG")
            .formats(&[Format::Yaml])
            .discover()
        {
            return path;
        }

        // Legacy fallback: tend/config.yaml (pre-shikumi convention)
        Self::legacy_default_path(&crate::xdg::resolver())
    }

    /// The pre-shikumi `<config>/tend/config.yaml` location, resolved through
    /// an explicit okiba so the invariant below is testable without mutating
    /// `std::env` (which races under parallel test execution).
    ///
    /// **Every arm of the old chain could yield a RELATIVE path** — the
    /// masked-branch class. `$XDG_CONFIG_HOME`
    /// was taken verbatim by `PathBuf::from`, so `XDG_CONFIG_HOME=""`
    /// resolved to a bare `tend/config.yaml` and `XDG_CONFIG_HOME=rel` to
    /// `rel/tend/config.yaml`; the home arm's own
    /// `unwrap_or_else(|| PathBuf::from("."))` produced
    /// `./.config/tend/config.yaml` for the same reason. That is not cosmetic
    /// here: `tend init` calls `create_dir_all(path.parent())` and writes, so
    /// a relative resolution scatters a config into whatever directory the
    /// operator happened to be standing in — a different one each time.
    ///
    /// okiba resolves this tier to the identical place for every valid
    /// configuration (`$XDG_CONFIG_HOME/tend` or `~/.config/tend`) and
    /// ignores a relative override instead of joining it.
    pub(crate) fn legacy_default_path(x: &okiba::Okiba) -> PathBuf {
        x.try_path(okiba::Tier::Config, "config.yaml")
            // No absolute `$XDG_CONFIG_HOME` and no usable `$HOME` at all:
            // fall back to the spec's SYSTEM-wide config location, which is
            // at least absolute and stable. A `tend init` there fails loudly
            // on permissions rather than silently seeding a per-cwd config.
            .unwrap_or_else(|_| {
                okiba::AbsPath::new("/etc/xdg/tend/config.yaml")
                    .expect("the spec's system-wide config location is absolute")
            })
            .into_path_buf()
    }

    /// Generate a starter config file.
    ///
    /// # Errors
    ///
    /// Returns an error if YAML serialization fails (should not happen with
    /// the well-known starter config, but callers get a typed error instead
    /// of a panic).
    pub fn generate_starter() -> Result<String> {
        /// Only the part a starter has to say: everything else is a real
        /// default (`tend config-show --effective` prints it), and writing
        /// it out would pin today's defaults into the operator's file.
        #[derive(Serialize)]
        struct Starter {
            workspaces: Vec<Workspace>,
        }
        let config = Starter {
            workspaces: vec![Workspace {
                name: "my-org".to_string(),
                provider: "github".to_string(),
                base_dir: "~/code/github/my-org".to_string(),
                clone_method: CloneMethod::Ssh,
                discover: true,
                track_repos: true,
                org: Some("my-org".to_string()),
                exclude: vec![".github".to_string()],
                extra_repos: vec![],
                flake_deps: HashMap::new(),
                watch: None,
                ai_tasks: vec![],
                prebuild: None,
                push_policy: PushPolicy::Main,
                pr_skill: None,
                push_ahead: false,
                conditions: crate::conditions::ConditionsConfig::default(),
                github_auth: None,
            }],
        };
        serde_yaml_ng::to_string(&config).context("serializing starter config")
    }
}

impl Workspace {
    /// Create a minimal workspace for testing.
    #[cfg(test)]
    pub(crate) fn test_default(name: &str) -> Self {
        Self {
            name: name.to_string(),
            provider: "github".to_string(),
            base_dir: "/tmp".to_string(),
            clone_method: CloneMethod::Ssh,
            discover: false,
            // Tracked, matching the prescribed default: a test workspace that
            // silently skipped its on-disk scan would make every status test
            // pass vacuously.
            track_repos: true,
            org: None,
            exclude: vec![],
            extra_repos: vec![],
            flake_deps: HashMap::new(),
            watch: None,
            ai_tasks: vec![],
            prebuild: None,
            push_policy: PushPolicy::Main,
            pr_skill: None,
            push_ahead: false,
            conditions: crate::conditions::ConditionsConfig::off(),
            github_auth: None,
        }
    }

    /// Resolve base_dir with shell expansion (~ → home dir)
    pub fn resolved_base_dir(&self) -> Result<PathBuf> {
        let expanded = shellexpand::tilde(&self.base_dir);
        Ok(PathBuf::from(expanded.as_ref()))
    }

    /// Build the clone URL for a repo name
    #[must_use]
    pub fn clone_url(&self, repo_name: &str) -> String {
        let org = self.org.as_deref().unwrap_or(&self.name);
        match self.clone_method {
            CloneMethod::Ssh => format!("git@github.com:{org}/{repo_name}.git"),
            CloneMethod::Https => format!("https://github.com/{org}/{repo_name}.git"),
        }
    }
}

/// Convenience wrapper — calls `Config::generate_starter()`.
pub(crate) fn generate_starter_config() -> Result<String> {
    Config::generate_starter()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build an okiba over an explicit environment — no `std::env` mutation,
    /// so this runs safely alongside every other test.
    fn okiba_with(xdg_config_home: Option<&str>, home: Option<&str>) -> okiba::Okiba {
        let x = xdg_config_home.map(str::to_string);
        let h = home.map(str::to_string);
        okiba::Okiba::from_env("tend", move |k| match k {
            "XDG_CONFIG_HOME" => x.clone(),
            "HOME" => h.clone(),
            _ => None,
        })
    }

    /// ── ★ THE MASKED BRANCH ───────────────────
    /// The `$XDG_CONFIG_HOME` arm was taken verbatim while the `$HOME` arm
    /// went through `dirs::home_dir()`, so *unsetting* the variable behaved
    /// correctly and *emptying* it did not — and unsetting is what anyone
    /// testing this would do. `tend init` writes to this path, so a relative
    /// result seeds a config into the current working directory.
    ///
    /// Red run: restore `std::env::var("XDG_CONFIG_HOME").map(PathBuf::from)`
    /// and the empty/relative rows below yield `tend/config.yaml` and
    /// `rel/x/tend/config.yaml`.
    #[test]
    fn no_environment_yields_a_relative_config_path() {
        for bogus in ["", "rel/x", "./x", "..", "x"] {
            let p = Config::legacy_default_path(&okiba_with(Some(bogus), Some("/home/u")));
            assert!(
                p.is_absolute(),
                "XDG_CONFIG_HOME={bogus:?} resolved to the relative {p:?}"
            );
            assert_eq!(
                p,
                PathBuf::from("/home/u/.config/tend/config.yaml"),
                "a rejected override must fall through to $HOME, not be joined"
            );
        }

        // The home arm's own `unwrap_or_else(|| PathBuf::from("."))` was the
        // second unguarded arm: no usable $HOME used to give
        // `./.config/tend/config.yaml`.
        for home in [None, Some(""), Some("rel/home")] {
            let p = Config::legacy_default_path(&okiba_with(None, home));
            assert!(
                p.is_absolute(),
                "HOME={home:?} resolved to the relative {p:?}"
            );
        }
    }

    /// The other half of the rule: a *valid* configuration must land exactly
    /// where it landed before, or the fix has quietly orphaned every existing
    /// config file.
    #[test]
    fn a_valid_configuration_resolves_where_it_always_did() {
        assert_eq!(
            Config::legacy_default_path(&okiba_with(Some("/x"), Some("/home/u"))),
            PathBuf::from("/x/tend/config.yaml"),
        );
        assert_eq!(
            Config::legacy_default_path(&okiba_with(None, Some("/home/u"))),
            PathBuf::from("/home/u/.config/tend/config.yaml"),
        );
    }

    #[test]
    fn test_config_load_valid_yaml() {
        let dir = std::env::temp_dir().join("tend-config-test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("test-config.yaml");
        let yaml = r#"
workspaces:
  - name: test-ws
    base_dir: /tmp/repos
    discover: false
"#;
        std::fs::write(&path, yaml).unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.workspaces.len(), 1);
        assert_eq!(cfg.workspaces[0].name, "test-ws");
        assert_eq!(cfg.workspaces[0].base_dir, "/tmp/repos");
        assert!(!cfg.workspaces[0].discover);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_config_load_nonexistent_file() {
        let result = Config::load(std::path::Path::new("/nonexistent/path/config.yaml"));
        assert!(result.is_err());
    }

    #[test]
    fn test_config_load_invalid_yaml() {
        let dir = std::env::temp_dir().join("tend-config-test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("bad-config.yaml");
        std::fs::write(&path, "{{{{ not valid yaml").unwrap();
        let result = Config::load(&path);
        assert!(result.is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_serde_defaults_provider() {
        let yaml = r#"
workspaces:
  - name: test
    base_dir: /tmp
"#;
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(cfg.workspaces[0].provider, "github");
    }

    #[test]
    fn test_serde_defaults_clone_method() {
        let yaml = r#"
workspaces:
  - name: test
    base_dir: /tmp
"#;
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(cfg.workspaces[0].clone_method, CloneMethod::Ssh);
    }

    #[test]
    fn test_serde_explicit_clone_method_https() {
        let yaml = r#"
workspaces:
  - name: test
    base_dir: /tmp
    clone_method: https
"#;
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(cfg.workspaces[0].clone_method, CloneMethod::Https);
    }

    #[test]
    fn test_serde_defaults_discover_false() {
        let yaml = r#"
workspaces:
  - name: test
    base_dir: /tmp
"#;
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        assert!(!cfg.workspaces[0].discover);
    }

    #[test]
    fn test_serde_defaults_empty_collections() {
        let yaml = r#"
workspaces:
  - name: test
    base_dir: /tmp
"#;
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let ws = &cfg.workspaces[0];
        assert!(ws.exclude.is_empty());
        assert!(ws.extra_repos.is_empty());
        assert!(ws.flake_deps.is_empty());
        assert!(ws.watch.is_none());
        assert!(ws.org.is_none());
    }

    #[test]
    fn test_clone_url_ssh() {
        let mut ws = Workspace::test_default("my-org");
        ws.org = Some("acme".to_string());
        assert_eq!(ws.clone_url("my-repo"), "git@github.com:acme/my-repo.git");
    }

    #[test]
    fn test_clone_url_https() {
        let mut ws = Workspace::test_default("my-org");
        ws.clone_method = CloneMethod::Https;
        ws.org = Some("acme".to_string());
        assert_eq!(
            ws.clone_url("my-repo"),
            "https://github.com/acme/my-repo.git"
        );
    }

    #[test]
    fn test_clone_url_falls_back_to_name_when_org_is_none() {
        let ws = Workspace::test_default("fallback-org");
        assert_eq!(ws.clone_url("repo"), "git@github.com:fallback-org/repo.git");
    }

    #[test]
    fn test_resolved_base_dir_tilde_expansion() {
        let mut ws = Workspace::test_default("test");
        ws.base_dir = "~/repos".to_string();
        let resolved = ws.resolved_base_dir().unwrap();
        assert!(!resolved.to_string_lossy().contains('~'));
        assert!(resolved.to_string_lossy().ends_with("/repos"));
    }

    #[test]
    fn test_resolved_base_dir_absolute_path_unchanged() {
        let mut ws = Workspace::test_default("test");
        ws.base_dir = "/absolute/path".to_string();
        let resolved = ws.resolved_base_dir().unwrap();
        assert_eq!(resolved, PathBuf::from("/absolute/path"));
    }

    #[test]
    fn test_generate_starter_config_is_valid_yaml() {
        let yaml = generate_starter_config().unwrap();
        let parsed: Config = serde_yaml_ng::from_str(&yaml).unwrap();
        assert_eq!(parsed.workspaces.len(), 1);
        assert_eq!(parsed.workspaces[0].name, "my-org");
        assert!(parsed.workspaces[0].discover);
        assert_eq!(parsed.workspaces[0].exclude, vec![".github".to_string()]);
    }

    #[test]
    fn test_watch_config_defaults() {
        let yaml = r#"
workspaces:
  - name: test
    base_dir: /tmp
    watch:
      enable: true
"#;
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let watch = cfg.workspaces[0].watch.as_ref().unwrap();
        assert!(watch.enable);
        assert!(!watch.auto_certify);
        assert!(!watch.auto_commit);
        assert!(watch.auto_propagate.is_none());
        assert!(watch.matrix_file.is_none());
        assert!(watch.post_hooks.is_empty());
        assert!(watch.file_watches.is_empty());
        assert!(watch.flake_input_watches.is_empty());
    }

    #[test]
    fn test_flake_input_mode_default_is_commits() {
        assert_eq!(default_flake_input_mode(), FlakeInputMode::Commits);
    }

    #[test]
    fn test_flake_input_mode_serde_roundtrip() {
        let yaml = "commits";
        let mode: FlakeInputMode = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(mode, FlakeInputMode::Commits);

        let yaml = "tags";
        let mode: FlakeInputMode = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(mode, FlakeInputMode::Tags);
    }

    #[test]
    fn test_clone_method_default_is_ssh() {
        assert_eq!(CloneMethod::default(), CloneMethod::Ssh);
    }

    #[test]
    fn test_flake_input_mode_default_is_commits_via_default() {
        assert_eq!(FlakeInputMode::default(), FlakeInputMode::Commits);
    }

    #[test]
    fn test_clone_method_display() {
        assert_eq!(CloneMethod::Ssh.to_string(), "ssh");
        assert_eq!(CloneMethod::Https.to_string(), "https");
    }

    #[test]
    fn test_flake_input_mode_display() {
        assert_eq!(FlakeInputMode::Commits.to_string(), "commits");
        assert_eq!(FlakeInputMode::Tags.to_string(), "tags");
    }

    #[test]
    fn test_clone_method_serde_roundtrip() {
        let yaml = "ssh";
        let method: CloneMethod = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(method, CloneMethod::Ssh);

        let yaml = "https";
        let method: CloneMethod = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(method, CloneMethod::Https);
    }

    #[test]
    fn test_nix_audit_config_defaults() {
        let yaml = r#"
workspaces:
  - name: test
    base_dir: /tmp
    watch:
      enable: true
      nix_audit:
        enable: true
"#;
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let nix_audit = cfg.workspaces[0]
            .watch
            .as_ref()
            .unwrap()
            .nix_audit
            .as_ref()
            .unwrap();
        assert!(nix_audit.enable);
        assert!(!nix_audit.auto_fix);
        assert!(!nix_audit.auto_propagate);
        assert!(nix_audit.db_path.is_none());
        assert!(nix_audit.post_hooks.is_empty());
    }

    #[test]
    fn test_flake_refresh_config_default_impl_matches_serde() {
        let fr = FlakeRefreshConfig::default();
        assert!(!fr.enable);
        assert_eq!(fr.interval, 3600);
        assert_eq!(fr.max_interval, 86400);
        assert_eq!(fr.branch, "main");
        assert!(fr.pull_before_update);
        assert_eq!(fr.update_command, "nix flake update");
        assert_eq!(fr.update_timeout, 600);
        assert_eq!(fr.commit_message, "flake.lock: nix flake update");
        // Deliberately flipped 2026-08-03: `auto_commit` defaulting true
        // meant `flake_refresh: {enable: true}` silently enabled
        // commit+push to main through the one refresh path with no
        // verification gate. This assertion previously pinned that.
        assert!(!fr.auto_commit, "a write flag must be opt-in");
        assert!(!fr.auto_propagate);
        assert!(fr.staleness_check);
    }

    #[test]
    fn test_nix_audit_config_default_impl() {
        let cfg = NixAuditConfig::default();
        assert!(!cfg.enable);
        assert!(!cfg.auto_fix);
        assert!(!cfg.auto_propagate);
        assert!(cfg.db_path.is_none());
        assert!(cfg.post_hooks.is_empty());
    }

    #[test]
    fn test_flake_refresh_config_defaults() {
        let yaml = r#"
workspaces:
  - name: test
    base_dir: /tmp
    watch:
      enable: true
      flake_refresh:
        enable: true
"#;
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let fr = cfg.workspaces[0]
            .watch
            .as_ref()
            .unwrap()
            .flake_refresh
            .as_ref()
            .unwrap();
        assert!(fr.enable);
        assert_eq!(fr.interval, 3600);
        assert_eq!(fr.max_interval, 86400);
        assert_eq!(fr.branch, "main");
        assert!(fr.pull_before_update);
        assert_eq!(fr.update_command, "nix flake update");
        assert_eq!(fr.update_timeout, 600);
        assert_eq!(fr.commit_message, "flake.lock: nix flake update");
        // Flipped with the serde default and the Default impl — all three
        // pinned the same unsafe default, and fixing one at a time is how
        // two of them survived the first pass.
        assert!(!fr.auto_commit, "a write flag must be opt-in");
        assert!(!fr.auto_propagate);
        assert!(fr.include.is_empty());
        assert!(fr.exclude.is_empty());
        assert!(fr.post_hooks.is_empty());
        assert!(fr.staleness_check);
    }

    #[test]
    fn test_config_full_watch_config_with_all_fields() {
        let yaml = r#"
workspaces:
  - name: test
    base_dir: /tmp
    clone_method: https
    discover: true
    org: my-org
    exclude:
      - .github
    extra_repos:
      - special-repo
    watch:
      enable: true
      matrix_file: ~/matrix.toml
      auto_certify: true
      auto_commit: true
      auto_propagate: my-nix-repo
      post_hooks:
        - trigger: after_certify
          command: echo
          args: ["done"]
          continue_on_error: true
      file_watches:
        - name: openapi
          org: myorg
          repo: myrepo
          path: spec.yaml
"#;
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let ws = &cfg.workspaces[0];
        let watch = ws.watch.as_ref().unwrap();
        assert!(watch.auto_certify);
        assert!(watch.auto_commit);
        assert_eq!(watch.auto_propagate.as_deref(), Some("my-nix-repo"));
        assert_eq!(watch.post_hooks.len(), 1);
        assert_eq!(watch.post_hooks[0].trigger, "after_certify");
        assert!(watch.post_hooks[0].continue_on_error);
        assert_eq!(watch.file_watches.len(), 1);
        assert_eq!(watch.file_watches[0].name, "openapi");
    }

    #[test]
    fn test_config_multiple_workspaces() {
        let yaml = r#"
workspaces:
  - name: ws-a
    base_dir: /tmp/a
  - name: ws-b
    base_dir: /tmp/b
    clone_method: https
"#;
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(cfg.workspaces.len(), 2);
        assert_eq!(cfg.workspaces[0].name, "ws-a");
        assert_eq!(cfg.workspaces[1].name, "ws-b");
        assert_eq!(cfg.workspaces[1].clone_method, CloneMethod::Https);
    }

    #[test]
    fn test_workspace_flake_deps_parsing() {
        let yaml = r#"
workspaces:
  - name: test
    base_dir: /tmp
    flake_deps:
      repo-a:
        - lib-x
        - lib-y
      repo-b:
        - repo-a
"#;
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let ws = &cfg.workspaces[0];
        assert_eq!(ws.flake_deps.len(), 2);
        assert_eq!(ws.flake_deps["repo-a"], vec!["lib-x", "lib-y"]);
        assert_eq!(ws.flake_deps["repo-b"], vec!["repo-a"]);
    }

    #[test]
    fn test_workspace_extra_repos_and_exclude() {
        let yaml = r#"
workspaces:
  - name: test
    base_dir: /tmp
    exclude:
      - .github
      - old-repo
    extra_repos:
      - special-repo
      - another-special
"#;
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let ws = &cfg.workspaces[0];
        assert_eq!(ws.exclude, vec![".github", "old-repo"]);
        assert_eq!(ws.extra_repos, vec!["special-repo", "another-special"]);
    }

    #[test]
    fn test_post_hook_all_fields() {
        let yaml = r#"
workspaces:
  - name: test
    base_dir: /tmp
    watch:
      enable: true
      post_hooks:
        - trigger: after_all
          command: ./my-script.sh
          args: ["$REPO", "$VERSION", "--flag"]
          working_dir: ~/scripts
          continue_on_error: false
"#;
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let hook = &cfg.workspaces[0].watch.as_ref().unwrap().post_hooks[0];
        assert_eq!(hook.trigger, "after_all");
        assert_eq!(hook.command, "./my-script.sh");
        assert_eq!(hook.args, vec!["$REPO", "$VERSION", "--flag"]);
        assert_eq!(hook.working_dir.as_deref(), Some("~/scripts"));
        assert!(!hook.continue_on_error);
    }

    #[test]
    fn test_file_watch_all_fields() {
        let yaml = r#"
workspaces:
  - name: test
    base_dir: /tmp
    watch:
      enable: true
      file_watches:
        - name: my-spec
          org: myorg
          repo: myrepo
          path: api/openapi.yaml
          download_to: ~/specs
          post_hooks:
            - trigger: on_change
              command: regenerate
              args: ["$CURRENT_FILE"]
"#;
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let fw = &cfg.workspaces[0].watch.as_ref().unwrap().file_watches[0];
        assert_eq!(fw.name, "my-spec");
        assert_eq!(fw.org, "myorg");
        assert_eq!(fw.repo, "myrepo");
        assert_eq!(fw.path, "api/openapi.yaml");
        assert_eq!(fw.download_to.as_deref(), Some("~/specs"));
        assert_eq!(fw.post_hooks.len(), 1);
        assert_eq!(fw.post_hooks[0].trigger, "on_change");
    }

    #[test]
    fn test_flake_input_watch_all_fields() {
        let yaml = r#"
workspaces:
  - name: test
    base_dir: /tmp
    watch:
      enable: true
      flake_input_watches:
        - name: claude
          repo: my-repo
          input: claude-code
          upstream: pleme-io/claude-code
          mode: tags
          auto_update: true
          auto_commit: true
          auto_propagate: nix-repo
"#;
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let fiw = &cfg.workspaces[0]
            .watch
            .as_ref()
            .unwrap()
            .flake_input_watches[0];
        assert_eq!(fiw.name, "claude");
        assert_eq!(fiw.repo, "my-repo");
        assert_eq!(fiw.input, "claude-code");
        assert_eq!(fiw.upstream.as_deref(), Some("pleme-io/claude-code"));
        assert_eq!(fiw.mode, FlakeInputMode::Tags);
        assert!(fiw.auto_update);
        assert!(fiw.auto_commit);
        assert_eq!(fiw.auto_propagate.as_deref(), Some("nix-repo"));
    }

    #[test]
    fn test_config_load_returns_error_context_on_invalid_yaml() {
        let dir = std::env::temp_dir().join("tend-config-test-ctx");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("bad-ctx.yaml");
        std::fs::write(&path, "{{{{ not valid yaml").unwrap();
        let result = Config::load(&path);
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains("bad-ctx.yaml"),
            "error should name the file it could not parse: {err}"
        );
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod tiered_tests {
    use super::*;
    use shikumi::{ConfigTier, TieredConfig};

    #[test]
    fn bare_is_zero_opinion() {
        let b = <Config as TieredConfig>::bare();
        assert!(b.workspaces.is_empty());

        let bw = <Workspace as TieredConfig>::bare();
        assert_eq!(bw.name, "");
        assert_eq!(bw.provider, "");
        assert_eq!(bw.base_dir, "");
        assert!(!bw.discover);
        assert!(bw.watch.is_none());
        assert!(bw.exclude.is_empty());
        assert!(bw.flake_deps.is_empty());

        let ba = <AiTaskConfig as TieredConfig>::bare();
        assert_eq!(ba.name, "");
        assert_eq!(ba.retries, 0);
        assert_eq!(ba.timeout_secs, 0);

        let bwatch = <WatchConfig as TieredConfig>::bare();
        assert!(!bwatch.enable);
        assert!(bwatch.flake_refresh.is_none());
        assert!(bwatch.ci_hygiene.is_none());

        let bch = <CiHygieneConfig as TieredConfig>::bare();
        assert!(!bch.enable);
        assert!(!bch.auto_cancel_duplicate_queued);
        assert_eq!(bch.recent_run_limit, 0);
        assert_eq!(bch.stale_queue_alert_minutes, 0);

        let bna = <NixAuditConfig as TieredConfig>::bare();
        assert!(!bna.enable);
        assert!(!bna.auto_fix);

        let bfr = <FlakeRefreshConfig as TieredConfig>::bare();
        assert!(!bfr.enable);
        assert_eq!(bfr.interval, 0);
        assert_eq!(bfr.branch, "");
        assert!(!bfr.pull_before_update);
        assert_eq!(bfr.update_command, "");
        assert!(!bfr.staleness_check);
    }

    #[test]
    fn prescribed_matches_default() {
        // Workspace prescribed_default applies the serde-default-fn values.
        let pw = <Workspace as TieredConfig>::prescribed_default();
        assert_eq!(pw.provider, default_provider());
        assert_eq!(pw.clone_method, default_clone_method());

        // AiTaskConfig prescribed_default carries default_retries/default_timeout.
        let pa = <AiTaskConfig as TieredConfig>::prescribed_default();
        assert_eq!(pa.retries, default_retries());
        assert_eq!(pa.timeout_secs, default_timeout());

        // CiHygieneConfig prescribed_default carries the curated auto-cancel + limits.
        let pch = <CiHygieneConfig as TieredConfig>::prescribed_default();
        assert!(pch.auto_cancel_duplicate_queued);
        assert_eq!(pch.recent_run_limit, default_recent_run_limit());
        assert_eq!(pch.stale_queue_alert_minutes, default_stale_queue_minutes());

        // FlakeRefreshConfig prescribed_default = the existing Default::default().
        let pfr = <FlakeRefreshConfig as TieredConfig>::prescribed_default();
        let dfr = FlakeRefreshConfig::default();
        assert_eq!(pfr.interval, dfr.interval);
        assert_eq!(pfr.branch, dfr.branch);
        assert_eq!(pfr.update_command, dfr.update_command);
        assert_eq!(pfr.staleness_check, dfr.staleness_check);
    }

    #[test]
    fn diff_bare_vs_default_is_non_empty() {
        // Workspace has serde-default-fn-driven differences.
        let b = <Workspace as TieredConfig>::bare();
        let d = <Workspace as TieredConfig>::prescribed_default();
        let diff = d.diff_against(&b);
        assert!(
            !diff.is_empty_diff(),
            "Workspace bare and prescribed_default must differ"
        );

        // AiTaskConfig retries/timeout differ.
        let ab = <AiTaskConfig as TieredConfig>::bare();
        let ad = <AiTaskConfig as TieredConfig>::prescribed_default();
        assert!(
            !ad.diff_against(&ab).is_empty_diff(),
            "AiTaskConfig bare and prescribed_default must differ"
        );

        // CiHygieneConfig has 3 curated defaults.
        let cb = <CiHygieneConfig as TieredConfig>::bare();
        let cd = <CiHygieneConfig as TieredConfig>::prescribed_default();
        assert!(
            !cd.diff_against(&cb).is_empty_diff(),
            "CiHygieneConfig bare and prescribed_default must differ"
        );

        // FlakeRefreshConfig has multiple curated defaults.
        let fb = <FlakeRefreshConfig as TieredConfig>::bare();
        let fd = <FlakeRefreshConfig as TieredConfig>::prescribed_default();
        assert!(
            !fd.diff_against(&fb).is_empty_diff(),
            "FlakeRefreshConfig bare and prescribed_default must differ"
        );
    }

    #[test]
    fn resolve_tier_dispatches() {
        assert_eq!(
            <Workspace as TieredConfig>::resolve_tier(ConfigTier::Bare).provider,
            ""
        );
        assert_eq!(
            <Workspace as TieredConfig>::resolve_tier(ConfigTier::Default).provider,
            "github"
        );
        assert_eq!(
            <AiTaskConfig as TieredConfig>::resolve_tier(ConfigTier::Bare).retries,
            0
        );
        assert_eq!(
            <AiTaskConfig as TieredConfig>::resolve_tier(ConfigTier::Default).retries,
            3
        );
        assert_eq!(
            <CiHygieneConfig as TieredConfig>::resolve_tier(ConfigTier::Default).recent_run_limit,
            50
        );
        assert_eq!(
            <FlakeRefreshConfig as TieredConfig>::resolve_tier(ConfigTier::Default).interval,
            3600
        );
        assert!(<Config as TieredConfig>::resolve_tier(ConfigTier::Bare)
            .workspaces
            .is_empty());
    }
}
