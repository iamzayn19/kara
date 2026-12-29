//! Resolve where inference comes from.
//!
//! Kara Core asks this module for an [`InferenceSession`] and gets back a
//! provider behind the [`InferenceProvider`] interface, or no provider plus
//! guidance. Nothing outside this crate knows whether inference runs on this
//! machine, on another Kara machine, or behind an OpenAI-compatible endpoint.
//!
//! Hardware-adaptive behaviour: local inference is optional. When the machine
//! cannot run a useful local model, or the user declines a download, Kara
//! keeps working as an agent client and recommends compute the user owns
//! elsewhere. Nothing is downloaded without explicit consent.

use crate::local::hardware::{format_bytes, HardwareInfo};
use crate::local::llamacpp::LlamaCppManager;
use crate::local::recommend::{memory_gate, recommend, Placement};
use crate::local::registry::{ModelSpec, Registry};
use crate::local::server::{reap_stale, LlamaServer, ServerOptions};
use crate::local::store::ModelStore;
use crate::openai::OpenAiCompatProvider;
use crate::InferenceProvider;
use kara_core::config::{Config, ProviderKind};
use kara_core::KaraPaths;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// How downloads that need consent are handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consent {
    /// Ask through the [`SetupUi`].
    Ask,
    /// Never download (non-interactive runs, editor start-up).
    Never,
    /// The user already consented (e.g. `kara models pull --yes`, or a
    /// confirmed choice in the editor).
    Granted,
}

/// What the user is asked before a model download.
#[derive(Debug, Clone)]
pub struct DownloadOffer {
    pub name: String,
    pub quantization: String,
    pub size_bytes: u64,
    pub partial_bytes: u64,
    pub memory_needed: u64,
    pub context: u32,
    pub license: String,
    pub source: String,
    pub revision: String,
    pub path: std::path::PathBuf,
    pub notes: String,
}

/// What the user is asked before installing a local runtime.
#[derive(Debug, Clone)]
pub struct RuntimeOffer {
    pub name: String,
    pub version: String,
    pub asset: String,
    pub size_bytes: u64,
    pub license: String,
    pub source: String,
}

/// Front-end hooks for consent and progress (terminal, editor, silent).
pub trait SetupUi: Send + Sync {
    fn confirm_model_download(&self, offer: &DownloadOffer) -> bool;
    fn confirm_runtime_install(&self, offer: &RuntimeOffer) -> bool;
    fn progress(&self, label: &str, done: u64, total: Option<u64>);
    fn progress_done(&self, label: &str, ok: bool);
    fn notice(&self, message: &str);
}

/// Declines everything and reports nothing.
pub struct SilentUi;

impl SetupUi for SilentUi {
    fn confirm_model_download(&self, _: &DownloadOffer) -> bool {
        false
    }
    fn confirm_runtime_install(&self, _: &RuntimeOffer) -> bool {
        false
    }
    fn progress(&self, _: &str, _: u64, _: Option<u64>) {}
    fn progress_done(&self, _: &str, _: bool) {}
    fn notice(&self, _: &str) {}
}

/// The resolved inference backend for a session.
pub struct InferenceSession {
    pub provider: Option<Arc<dyn InferenceProvider>>,
    pub kind: ProviderKind,
    /// Human-readable description, e.g. "Qwen3-4B Q4_K_M (local, 32k context)".
    pub label: String,
    pub context: Option<u32>,
    /// Registry model when inference is local.
    pub local_model: Option<ModelSpec>,
    /// OpenAI-compatible base URL serving this session (for `kara serve --inference`).
    pub upstream: Option<String>,
    pub upstream_key: Option<String>,
    /// When no provider is available: why, and what the user can do.
    pub guidance: Option<String>,
    server: Option<LlamaServer>,
}

impl InferenceSession {
    pub fn none(guidance: impl Into<String>) -> Self {
        Self {
            provider: None,
            kind: ProviderKind::Local,
            label: "none".into(),
            context: None,
            local_model: None,
            upstream: None,
            upstream_key: None,
            guidance: Some(guidance.into()),
            server: None,
        }
    }

    pub fn is_available(&self) -> bool {
        self.provider.is_some()
    }

    /// PID of a local runtime process, if one was started.
    pub fn runtime_pid(&self) -> Option<u32> {
        self.server.as_ref().and_then(|s| s.pid())
    }

    pub fn runtime_log(&self) -> Option<&std::path::Path> {
        self.server.as_ref().map(|s| s.log_file.as_path())
    }

    pub async fn shutdown(&mut self) {
        if let Some(mut s) = self.server.take() {
            s.stop().await;
        }
    }
}

/// How to continue without local inference.
pub fn remote_options() -> String {
    "Kara works without local inference. Point it at compute you own:\n  \
     kara connect http://<host>:7878            another machine running `kara serve --inference`\n  \
     kara config set inference.provider ollama   or lmstudio / vllm / openai_compat (with inference.endpoint)"
        .to_string()
}

/// Bearer token for an endpoint: `api_key_env`, else `api_key_file`.
pub fn endpoint_key(config: &Config) -> Option<String> {
    let inf = &config.inference;
    if !inf.api_key_env.is_empty() {
        if let Ok(v) = std::env::var(&inf.api_key_env) {
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    if !inf.api_key_file.is_empty() {
        return std::fs::read_to_string(&inf.api_key_file)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
    }
    None
}

pub struct ResolveRequest<'a> {
    pub config: &'a Config,
    pub paths: &'a KaraPaths,
    pub registry: &'a Registry,
    pub consent: Consent,
    pub ui: &'a dyn SetupUi,
    /// Overrides the configured source: "auto", a registry id (local), or
    /// `None` for the configuration's choice.
    pub model_override: Option<&'a str>,
    /// Cancels a model or runtime download started by this request; the
    /// partial file is kept for resuming.
    pub cancel: Option<&'a CancellationToken>,
}

/// Resolve the configured inference source. Errors are only returned for
/// real failures (e.g. a runtime that will not start); "no inference
/// available" is a normal outcome with guidance.
pub async fn resolve(req: ResolveRequest<'_>) -> anyhow::Result<InferenceSession> {
    if req.config.inference.provider.is_endpoint() && req.model_override.is_none() {
        return Ok(resolve_endpoint(req.config).await);
    }
    resolve_local(req).await
}

async fn resolve_endpoint(config: &Config) -> InferenceSession {
    let kind = config.inference.provider;
    let Some(endpoint) = config.endpoint() else {
        return InferenceSession::none(format!(
            "inference.provider = \"{}\" needs an endpoint: kara config set inference.endpoint <url>",
            kind.as_str()
        ));
    };
    let key = endpoint_key(config);
    let wanted = config.inference.model.trim();
    let mut model = if wanted == "auto" {
        String::new()
    } else {
        wanted.to_string()
    };
    let probe = OpenAiCompatProvider::new(&endpoint, &model).with_api_key(key.clone());
    match probe.list_models().await {
        Ok(models) => {
            if model.is_empty() {
                match models.first() {
                    Some(m) => model = m.clone(),
                    None => {
                        return InferenceSession::none(format!(
                        "{endpoint} serves no models. Load a model there, or set inference.model."
                    ))
                    }
                }
            }
        }
        Err(e) => {
            if model.is_empty() {
                return InferenceSession::none(format!(
                    "cannot reach the {} at {endpoint}: {e}\n{}",
                    kind.label(),
                    remote_options()
                ));
            }
            // Some servers do not implement /models; try anyway.
        }
    }
    let ctx = Some(if config.inference.context_length > 0 {
        config.inference.context_length
    } else {
        32768
    });
    let provider = OpenAiCompatProvider::new(&endpoint, &model)
        .with_api_key(key.clone())
        .with_label(kind.label())
        .with_context_length(ctx);
    InferenceSession {
        provider: Some(Arc::new(provider)),
        kind,
        label: format!("{model} ({}, {endpoint})", kind.label()),
        context: ctx,
        local_model: None,
        upstream: Some(endpoint),
        upstream_key: key,
        guidance: None,
        server: None,
    }
}

/// Choose a registry model for this machine (or the requested one).
pub fn choose_model(
    config: &Config,
    registry: &Registry,
    hw: &HardwareInfo,
    requested: Option<&str>,
) -> Result<(ModelSpec, u32, Option<Placement>), String> {
    let rec = recommend(registry, hw);
    let configured = config.inference.model.trim();
    let id = match requested {
        Some(id) if id != "auto" => Some(id.to_string()),
        Some(_) => None,
        None if !configured.is_empty() && configured != "auto" => Some(configured.to_string()),
        None => None,
    };
    let (spec, ctx, placement) = match id {
        Some(id) => {
            let spec = registry
                .get(&id)
                .ok_or_else(|| format!("unknown model `{id}`; see `kara models`"))?
                .clone();
            let cand = rec.candidates.iter().find(|c| c.id == spec.id);
            // A model picked explicitly (an earlier session's choice, or
            // `--model`) that no longer comfortably fits used to fall back
            // to its *largest* default context here — backwards, and the
            // opposite of what the auto-recommend path already does for
            // the same model (shrink toward min_context). Smallest first:
            // the live memory_gate_message check below still has the
            // final say and refuses outright if even that doesn't fit.
            let ctx = cand
                .filter(|c| c.fits)
                .map(|c| c.context)
                .unwrap_or(spec.min_context);
            (spec, ctx, cand.and_then(|c| c.placement.clone()))
        }
        None => match rec.model.clone() {
            Some(spec) => (spec, rec.context, rec.placement.clone()),
            None => {
                return Err(format!(
                    "This machine has about {} available for models, which is not enough for a useful local model.\n{}",
                    format_bytes(rec.budget),
                    remote_options()
                ))
            }
        },
    };
    let ctx = if config.inference.context_length > 0 {
        config.inference.context_length
    } else {
        ctx
    };
    Ok((spec, ctx, placement))
}

pub fn download_offer(spec: &ModelSpec, context: u32, store: &ModelStore) -> DownloadOffer {
    DownloadOffer {
        name: spec.name.clone(),
        quantization: spec.quantization.clone(),
        size_bytes: spec.size_bytes,
        partial_bytes: store.partial_bytes(spec),
        memory_needed: spec.memory_needed(context),
        context,
        license: spec.license.clone(),
        source: spec.source_url(),
        revision: spec.revision.clone(),
        path: store.path_for(spec),
        notes: spec.notes.clone(),
    }
}

/// Download a model with progress through the UI.
pub async fn download_model(
    store: &ModelStore,
    spec: &ModelSpec,
    ui: &dyn SetupUi,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let label = spec.name.clone();
    let res = store
        .download(
            spec,
            &|p| ui.progress(&label, p.downloaded, p.total),
            cancel,
        )
        .await;
    ui.progress_done(&label, res.is_ok());
    res.map(|_| ())
}

/// Locate the local runtime, installing it after consent if missing.
pub async fn ensure_runtime(
    config: &Config,
    paths: &KaraPaths,
    hw: &HardwareInfo,
    consent: Consent,
    ui: &dyn SetupUi,
    cancel: Option<&CancellationToken>,
) -> anyhow::Result<std::path::PathBuf> {
    let no_cancel = CancellationToken::new();
    let cancel = cancel.unwrap_or(&no_cancel);
    let mgr = LlamaCppManager::new(&paths.runtimes_dir());
    if let Some(found) = mgr.locate(&config.inference.local.server_path) {
        return Ok(found.binary().to_path_buf());
    }
    let asset = mgr.pin.select(hw).ok_or_else(|| {
        anyhow::anyhow!(
            "no prebuilt local runtime for {}/{}; install llama-server and set inference.local.server_path, or use another inference provider",
            hw.os,
            hw.arch
        )
    })?;
    let offer = RuntimeOffer {
        name: "llama.cpp".into(),
        version: mgr.pin.tag.clone(),
        asset: asset.name.clone(),
        size_bytes: asset.size + asset.extra_size.unwrap_or(0),
        license: mgr.pin.license.clone(),
        source: format!("https://github.com/{}", mgr.pin.repo),
    };
    let ok = match consent {
        Consent::Never => false,
        Consent::Granted => true,
        Consent::Ask => ui.confirm_runtime_install(&offer),
    };
    if !ok {
        anyhow::bail!(
            "the local runtime is not installed. Run `kara models pull <id>` to install it, or use another inference provider.\n{}",
            remote_options()
        );
    }
    let label = format!("{} {}", offer.name, offer.version);
    let rec = mgr
        .install(
            hw,
            &|_, p| ui.progress(&label, p.downloaded, p.total),
            cancel,
        )
        .await;
    ui.progress_done(&label, rec.is_ok());
    Ok(rec?.binary)
}

/// `None` if it's safe to load `needed` bytes right now; otherwise the
/// guidance message to show instead of loading.
///
/// Two independent checks, not one: macOS (and to a lesser extent Linux)
/// report "available" memory generously — inactive, cached and purgeable
/// pages all count as "available" even though reclaiming them during one
/// large allocation causes real paging pressure while it happens. A
/// machine reporting 9GB "available" can still stutter hard loading a
/// 7.5GB model, which is exactly what happened testing this: the
/// available-based check alone passed, the load was fine on paper, and
/// the machine still spent the load under heavy reclaim pressure.
///
/// So: headroom over the estimate (35%, floor 512MB) against `available`,
/// *and* a hard ceiling against `total` that no "available" number can
/// talk its way past — nothing gets to ask for more than half the
/// machine's total memory in one shot, full stop.
pub(crate) fn memory_gate_message(
    model_id: &str,
    needed: u64,
    available: u64,
    total: u64,
) -> Option<String> {
    let headroom = (needed * 35 / 100).max(512 << 20);
    let required = needed.saturating_add(headroom);
    if needed > total / 2 {
        return Some(format!(
            "{model_id} needs about {} to load, more than half this machine's {} of memory \
             (even if some of that looks \"available\" right now — reclaiming it during the \
             load is itself what causes a stall). Pick a smaller model: \
             `kara config set inference.model auto`.",
            format_bytes(needed),
            format_bytes(total),
        ));
    }
    if available >= required {
        return None;
    }
    Some(format!(
        "{model_id} needs about {} free to load safely right now, but only {} is available \
         (another program — possibly another Kara session — may already be using it). \
         Close something and try again, or choose a smaller model (`kara models`).",
        format_bytes(required),
        format_bytes(available),
    ))
}

type Choice = (ModelSpec, u32, Option<Placement>);

/// The first option that passes the memory gate, shortening its context
/// (never below the model's minimum) before moving on to the next.
fn loads_now(options: Vec<Choice>, fixed_context: bool, hw: &HardwareInfo) -> Option<Choice> {
    options
        .into_iter()
        .find_map(|(spec, mut ctx, placement)| loop {
            if memory_gate(&spec, ctx, placement.as_ref(), hw, hw.available_ram).is_none() {
                return Some((spec, ctx, placement));
            }
            if fixed_context || ctx <= spec.min_context {
                return None;
            }
            ctx = (ctx / 2).max(spec.min_context);
        })
}

/// What to run when nothing passes the memory gate: the first option that fits
/// in what is free with its weights read from disk, else the smallest one.
/// `None` when even that is too much for the machine.
fn loads_slowly(options: &[Choice], hw: &HardwareInfo) -> Option<Choice> {
    let mut small: Vec<&Choice> = options
        .iter()
        .filter(|(m, ..)| m.runs_from_disk(hw.total_ram))
        .collect();
    small.sort_by_key(|(m, ..)| {
        let need = m.memory_needed_low(m.min_context);
        // Stable: the ones that fit keep their best-first order.
        if need <= hw.available_ram {
            0
        } else {
            need
        }
    });
    small
        .first()
        .map(|(m, ctx, p)| (m.clone(), (*ctx).min(m.min_context), p.clone()))
}

/// Models already downloaded that fit this machine, best first.
fn installed_choices(
    config: &Config,
    registry: &Registry,
    hw: &HardwareInfo,
    installed: impl Fn(&ModelSpec) -> bool,
) -> Vec<Choice> {
    recommend(registry, hw)
        .candidates
        .iter()
        .filter(|c| c.fits && registry.get(&c.id).is_some_and(&installed))
        .filter_map(|c| choose_model(config, registry, hw, Some(&c.id)).ok())
        .collect()
}

/// Start the model server, on the processor alone if the graphics driver fails.
async fn start_server(
    opts: ServerOptions,
    may_fall_back: bool,
    ui: &dyn SetupUi,
) -> anyhow::Result<LlamaServer> {
    match LlamaServer::start(opts.clone()).await {
        Err(e) if may_fall_back => {
            ui.notice(&format!(
                "The model did not start with the graphics driver, using the processor instead. ({})",
                e.to_string().lines().next().unwrap_or_default()
            ));
            let mut cpu = opts;
            cpu.gpu_layers = 0;
            cpu.cpu_moe = false;
            cpu.extra_args.extend(["--device".into(), "none".into()]);
            LlamaServer::start(cpu).await
        }
        r => r,
    }
}

async fn resolve_local(req: ResolveRequest<'_>) -> anyhow::Result<InferenceSession> {
    let models_dir = req.paths.models_dir();
    let hw = tokio::task::spawn_blocking(move || HardwareInfo::detect(&models_dir)).await?;
    let (mut spec, mut ctx, mut placement) =
        match choose_model(req.config, req.registry, &hw, req.model_override) {
            Ok(x) => x,
            Err(guidance) => return Ok(InferenceSession::none(guidance)),
        };
    let store = ModelStore::new(&req.paths.models_dir());
    if !store.is_installed(&spec) {
        let offer = download_offer(&spec, ctx, &store);
        let ok = match req.consent {
            Consent::Never => false,
            Consent::Granted => true,
            Consent::Ask => req.ui.confirm_model_download(&offer),
        };
        if ok {
            let no_cancel = CancellationToken::new();
            download_model(&store, &spec, req.ui, req.cancel.unwrap_or(&no_cancel)).await?;
        } else {
            // A model named for this run is never swapped for another one.
            let fallback = match req.model_override {
                None => installed_choices(req.config, req.registry, &hw, |s| store.is_installed(s))
                    .into_iter()
                    .next(),
                Some(_) => None,
            };
            let Some(found) = fallback else {
                return Ok(InferenceSession::none(format!(
                    "The local model {} isn't downloaded. To use it on this machine: kara models pull {} ({}).\n{}",
                    spec.name,
                    spec.id,
                    format_bytes(spec.size_bytes),
                    remote_options()
                )));
            };
            req.ui.notice(&format!(
                "{} isn't downloaded; using {}, which is installed.",
                spec.name, found.0.name
            ));
            (spec, ctx, placement) = found;
        }
    }

    // Reuse an already-running server for this exact model instead of
    // loading a second full copy into RAM. This is what actually turns a
    // "fine on its own" machine into a frozen one: two Kara clients
    // starting close together (two windows, the CLI plus the desktop app,
    // a restart racing a still-shutting-down previous run) each loading
    // their own multi-GB copy of the same model at once.
    if let Some(base_url) =
        crate::local::server::find_running(&req.paths.logs_dir(), &store.path_for(&spec)).await
    {
        let provider = OpenAiCompatProvider::new(&base_url, &spec.id)
            .with_label("local")
            .with_context_length(Some(ctx));
        return Ok(InferenceSession {
            provider: Some(Arc::new(provider)),
            kind: ProviderKind::Local,
            label: format!(
                "{} {} (local, {}k context, shared with another Kara session)",
                spec.name,
                spec.quantization,
                ctx / 1024
            ),
            context: Some(ctx),
            local_model: Some(spec),
            upstream: Some(base_url),
            upstream_key: None,
            guidance: None,
            server: None,
        });
    }

    let mut low_memory = false;
    // Live safety gate, re-checked on every start — not just when a model is
    // first recommended. A model picked in an earlier session (or `--model`)
    // skips the recommender's own fit check entirely, which is how a
    // machine under memory pressure right now (another Kara process already
    // holding a model in RAM, another app, swap) still got a fresh
    // multi-GB `llama-server` thrown at it and hung.
    if let Some(msg) = memory_gate(&spec, ctx, placement.as_ref(), &hw, hw.available_ram) {
        let mut options = vec![(spec.clone(), ctx, placement.clone())];
        // A model named for this run is never swapped for another one.
        if req.model_override.is_none() {
            options.extend(installed_choices(req.config, req.registry, &hw, |s| {
                store.is_installed(s) && s.size_bytes < spec.size_bytes
            }));
        }
        let fixed_context = req.config.inference.context_length > 0;
        let found = match loads_now(options.clone(), fixed_context, &hw) {
            Some(found) => {
                req.ui.notice(&format!(
                    "Memory is tight right now: using {} with {}k tokens of context.",
                    found.0.name,
                    found.1 / 1024
                ));
                found
            }
            None => {
                let Some(found) = loads_slowly(&options, &hw) else {
                    return Ok(InferenceSession::none(msg));
                };
                let free = hw.available_ram;
                req.ui.notice(&if found.0.memory_needed_low(found.1) <= free {
                    format!(
                        "Little memory is free, so {} is read from disk as it runs. It works, but slower; closing other programs speeds it up.",
                        found.0.name
                    )
                } else {
                    format!(
                        "Only {} of memory is free, less than {} takes: expect about a word per second or less. Close other programs, or use a smaller model (`kara models`) or another machine (`kara connect`).",
                        format_bytes(free),
                        found.0.name
                    )
                });
                low_memory = true;
                found
            }
        };
        (spec, ctx, placement) = found;
    }

    if spec.tier == "minimal" {
        req.ui.notice(&format!(
            "{} is too small for reliable code changes: use it for questions, and check anything it edits.",
            spec.name
        ));
    }

    let binary =
        ensure_runtime(req.config, req.paths, &hw, req.consent, req.ui, req.cancel).await?;
    let local = &req.config.inference.local;
    let accelerated = hw.metal || hw.cuda || hw.rocm || hw.vulkan;
    let opts = ServerOptions {
        binary,
        model_path: store.path_for(&spec),
        host: local.bind_host.clone(),
        context: ctx,
        gpu_layers: if accelerated && !low_memory {
            local.gpu_layers
        } else {
            0
        },
        cpu_moe: placement == Some(Placement::PartialOffload),
        low_memory,
        threads: hw.inference_threads(),
        alias: spec.id.clone(),
        reasoning: req.config.inference.reasoning.clone(),
        reasoning_budget: if req.config.inference.reasoning_budget != 0 {
            req.config.inference.reasoning_budget
        } else {
            spec.reasoning_budget
        },
        extra_args: local.extra_args.clone(),
        log_file: req.paths.logs_dir().join("local-runtime.log"),
        startup_timeout: Duration::from_secs(local.startup_timeout_secs),
    };
    let reaped = reap_stale(&req.paths.logs_dir());
    if reaped > 0 {
        req.ui.notice(&format!(
            "stopped {reaped} local runtime process(es) left behind by an earlier Kara run"
        ));
    }
    // Only one Metal driver exists; on other systems a bad one is common.
    let may_fall_back = accelerated && !hw.metal && opts.gpu_layers != 0;
    let server = start_server(opts, may_fall_back, req.ui).await?;
    let provider = OpenAiCompatProvider::new(&server.base_url, &spec.id)
        .with_label("local")
        .with_context_length(Some(ctx));
    Ok(InferenceSession {
        provider: Some(Arc::new(provider)),
        kind: ProviderKind::Local,
        label: format!(
            "{} {} (local, {}k context)",
            spec.name,
            spec.quantization,
            ctx / 1024
        ),
        context: Some(ctx),
        local_model: Some(spec),
        upstream: Some(server.base_url.clone()),
        upstream_key: None,
        guidance: None,
        server: Some(server),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::hardware::HardwareInfo;

    #[test]
    fn explicitly_configured_model_shrinks_context_when_tight_not_grows() {
        // A machine that can't comfortably run qwen3-4b at its full
        // 32768-token default, but was explicitly configured to use it
        // (an earlier, roomier session). Must get the smallest context,
        // not the largest — the bug that let a 16GB machine's explicitly
        // configured model reach for a 32k-context ~7.5GB load.
        let hw = HardwareInfo {
            total_ram: 6 << 30,
            available_ram: 3 << 30,
            unified_memory: true,
            metal: true,
            disk_free: Some(50 << 30),
            ..Default::default()
        };
        let mut config = Config::default();
        config.inference.model = "qwen3-4b-q4_k_m".into();
        let (spec, ctx, _) =
            choose_model(&config, &Registry::builtin(), &hw, None).expect("should resolve");
        assert_eq!(spec.id, "qwen3-4b-q4_k_m");
        assert_eq!(
            ctx, spec.min_context,
            "should shrink to the smallest context, not default_context"
        );
        assert_ne!(ctx, spec.default_context);
    }

    #[test]
    fn an_installed_model_is_found_when_the_configured_one_is_missing() {
        let hw = HardwareInfo {
            total_ram: 16 << 30,
            available_ram: 11 << 30,
            unified_memory: true,
            metal: true,
            disk_free: Some(50 << 30),
            ..Default::default()
        };
        let mut config = Config::default();
        config.inference.model = "qwen3-1.7b-q4_k_m".into();
        let pick = |have: &str| {
            installed_choices(&config, &Registry::builtin(), &hw, |s| s.id == have)
                .into_iter()
                .next()
                .map(|(s, _, _)| s.id)
        };
        assert_eq!(pick("qwen3-4b-q4_k_m").as_deref(), Some("qwen3-4b-q4_k_m"));
        assert_eq!(
            pick("qwen3.6-35b-a3b-q4_k_m"),
            None,
            "installed but too big"
        );
        assert_eq!(pick("nothing"), None);
    }

    #[test]
    fn tight_memory_shortens_context_then_tries_a_smaller_model() {
        let reg = Registry::builtin();
        let big = reg.get("qwen3-4b-q4_k_m").unwrap().clone();
        let small = reg.get("qwen3-1.7b-q4_k_m").unwrap().clone();
        let options = || vec![(big.clone(), 32768, None), (small.clone(), 16384, None)];
        let pick = |available_gb: u64, fixed| {
            let hw = HardwareInfo {
                total_ram: 16 << 30,
                available_ram: available_gb << 30,
                ..Default::default()
            };
            loads_now(options(), fixed, &hw).map(|(s, ctx, _)| (s.id, ctx))
        };
        assert_eq!(pick(12, false), Some((big.id.clone(), 32768)));
        assert_eq!(pick(8, false), Some((big.id.clone(), 16384)));
        assert_eq!(pick(8, true), Some((small.id.clone(), 16384)));
        assert_eq!(pick(4, false), Some((small.id.clone(), 8192)));
        assert_eq!(pick(2, false), None);
    }

    #[test]
    fn a_full_machine_still_runs_a_small_model() {
        let reg = Registry::builtin();
        let options: Vec<Choice> = ["qwen3.5-4b-q4_k_m", "qwen3.5-2b-q4_k_m"]
            .iter()
            .map(|id| (reg.get(id).unwrap().clone(), 32768, None))
            .collect();
        let pick = |total_gb: u64, free_mb: u64| {
            let hw = HardwareInfo {
                total_ram: total_gb << 30,
                available_ram: free_mb << 20,
                ..Default::default()
            };
            assert!(loads_now(options.clone(), false, &hw).is_none());
            loads_slowly(&options, &hw).map(|(m, ctx, _)| (m.name, ctx))
        };
        let two = Some(("Qwen3.5-2B".to_string(), 8192));
        assert_eq!(pick(8, 2000), two, "the one that fits in what is free");
        assert_eq!(pick(4, 300), two, "nothing fits: the smallest");
        assert_eq!(pick(16, 2500), two);
        assert_eq!(pick(2, 300), None, "too big for the machine");
    }

    fn tiny() -> HardwareInfo {
        HardwareInfo {
            total_ram: 1 << 30,
            available_ram: 1 << 29,
            ..Default::default()
        }
    }

    #[test]
    fn memory_gate_refuses_a_close_call_instead_of_guessing() {
        let one_gb = 1u64 << 30;
        let plenty_total = 64 << 30;
        // Comfortably clears needed + 35% headroom.
        assert!(memory_gate_message("m", one_gb, one_gb * 2, plenty_total).is_none());
        // Technically more than `needed`, but inside the headroom: refuse.
        let msg = memory_gate_message("m", one_gb, one_gb + (one_gb / 10), plenty_total).unwrap();
        assert!(msg.contains("another Kara session"), "{msg}");
        assert!(msg.contains("kara models"), "{msg}");
    }

    #[test]
    fn memory_gate_floor_covers_tiny_models_too() {
        // A tiny model's 35% headroom could round to a few MB; the 512MB
        // floor is what actually protects a low-RAM machine from a close
        // call on a 100MB model.
        let tiny_model = 100u64 << 20;
        let plenty_total = 64 << 30;
        assert!(
            memory_gate_message("m", tiny_model, tiny_model + (400 << 20), plenty_total).is_some()
        );
        assert!(
            memory_gate_message("m", tiny_model, tiny_model + (600 << 20), plenty_total).is_none()
        );
    }

    #[test]
    fn memory_gate_rejects_half_the_machine_even_if_available_says_yes() {
        // Isolates the total-RAM ceiling specifically: `available` is set
        // to the full 16GB total (as generous as the OS's "available"
        // figure could possibly be — this is what tonight's near-miss
        // actually looked like, since cache/inactive pages count as
        // "available" even under real memory pressure), which clears the
        // 35%-headroom check on its own. Needing 9GB of a 16GB machine
        // (56%) must still be refused by the ceiling regardless.
        let total = 16u64 << 30;
        let needed = 9u64 << 30;
        let available = total;
        let msg = memory_gate_message("qwen3-4b", needed, available, total).unwrap();
        assert!(msg.contains("more than half"), "{msg}");
    }

    #[test]
    fn memory_gate_allows_well_under_half_the_machine() {
        let total = 16u64 << 30;
        let needed = 2u64 << 30;
        let available = 10u64 << 30;
        assert!(memory_gate_message("small-model", needed, available, total).is_none());
    }

    #[test]
    fn weak_machine_gets_guidance_not_an_error() {
        let err =
            choose_model(&Config::default(), &Registry::builtin(), &tiny(), None).unwrap_err();
        assert!(err.contains("not enough for a useful local model"), "{err}");
        assert!(err.contains("kara connect"), "{err}");
    }

    #[tokio::test]
    async fn weak_machine_resolves_to_no_inference_and_downloads_nothing() {
        // KARA_HOME-style paths in a temp dir; the real machine is used for
        // detection, so force an impossible model instead of relying on RAM.
        let d = tempfile::tempdir().unwrap();
        let paths = KaraPaths::at(d.path());
        let mut config = Config::default();
        config.inference.model = "qwen3-4b-q4_k_m".into();
        let s = resolve(ResolveRequest {
            config: &config,
            paths: &paths,
            registry: &Registry::builtin(),
            consent: Consent::Never,
            ui: &SilentUi,
            model_override: None,
            cancel: None,
        })
        .await
        .unwrap();
        assert!(!s.is_available());
        assert!(s.guidance.unwrap().contains("kara models pull"));
        assert!(
            std::fs::read_dir(d.path()).map(|r| r.count()).unwrap_or(0) == 0
                || !paths.models_dir().join("ggml-org__Qwen3-4B-GGUF").exists()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failing_graphics_driver_falls_back_to_the_processor() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let binary = d.path().join("llama-server");
        // Stands in for a driver crash: it only serves with `--device none`.
        std::fs::write(
            &binary,
            r#"#!/bin/sh
case "$*" in *"--device none"*) ;; *) exit 1 ;; esac
while [ "$1" != "--port" ]; do shift; done
exec python3 -c '
import socket, sys
s = socket.create_server(("127.0.0.1", int(sys.argv[1])))
while True:
    c = s.accept()[0]
    c.recv(4096)
    c.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    c.close()
' "$2"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(d.path().join("m.gguf"), "x").unwrap();
        let opts = ServerOptions {
            binary,
            model_path: d.path().join("m.gguf"),
            host: "127.0.0.1".into(),
            context: 8192,
            gpu_layers: -1,
            cpu_moe: false,
            low_memory: false,
            threads: 1,
            alias: "m".into(),
            reasoning: "auto".into(),
            reasoning_budget: -1,
            extra_args: vec![],
            log_file: d.path().join("log"),
            startup_timeout: Duration::from_secs(20),
        };
        assert!(start_server(opts.clone(), false, &SilentUi).await.is_err());
        let mut server = start_server(opts, true, &SilentUi).await.unwrap();
        assert!(server.is_running());
        server.stop().await;
    }

    #[tokio::test]
    async fn unreachable_endpoint_gives_guidance() {
        let mut config = Config::default();
        config.inference.provider = ProviderKind::OpenaiCompat;
        config.inference.endpoint = "http://127.0.0.1:9/v1".into();
        let d = tempfile::tempdir().unwrap();
        let s = resolve(ResolveRequest {
            config: &config,
            paths: &KaraPaths::at(d.path()),
            registry: &Registry::builtin(),
            consent: Consent::Never,
            ui: &SilentUi,
            model_override: None,
            cancel: None,
        })
        .await
        .unwrap();
        assert!(!s.is_available());
        assert!(s.guidance.unwrap().contains("cannot reach"));
    }

    #[test]
    fn endpoint_key_from_file() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("token");
        std::fs::write(&f, "abc\n").unwrap();
        let mut c = Config::default();
        c.inference.api_key_file = f.display().to_string();
        assert_eq!(endpoint_key(&c).as_deref(), Some("abc"));
    }
}
