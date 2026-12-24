//! Search engines behind one interface: the builtin rqmd (linked in, runs
//! in-process) or an external qmd binary (child processes + reverse proxy).

#[cfg(all(test, feature = "builtin-engine"))]
mod access_tests;
#[cfg(feature = "builtin-engine")]
pub mod builtin;
pub mod external;
#[cfg(feature = "builtin-engine")]
mod mcp;
#[cfg(feature = "builtin-engine")]
mod scoped;
#[cfg(feature = "builtin-engine")]
mod tools;
#[cfg(all(test, feature = "builtin-engine"))]
mod wire_tests;
#[cfg(feature = "builtin-engine")]
mod worker;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;

use crate::config::EmbedConfig;
use crate::metrics::{metric_add, metric_set, unix_now};

pub struct EmbedStats {
    pub chunks: Option<u64>,
    pub docs: Option<u64>,
    /// Chunks that could not be embedded (tried again in the next run).
    pub errors: u64,
    pub summary: String,
}

pub enum Engine {
    #[cfg(feature = "builtin-engine")]
    Builtin(builtin::Builtin),
    External(Arc<external::External>),
}

impl Engine {
    pub fn name(&self) -> &'static str {
        match self {
            #[cfg(feature = "builtin-engine")]
            Engine::Builtin(_) => "builtin",
            Engine::External(_) => "external",
        }
    }

    /// Service for every request the server doesn't answer itself
    /// (/mcp, /query, /search, /health).
    pub fn router(&self) -> Router {
        match self {
            #[cfg(feature = "builtin-engine")]
            Engine::Builtin(b) => b.router(),
            Engine::External(e) => external::router(Arc::clone(e)),
        }
    }

    /// Incremental re-index of all collections; returns a one-line summary.
    pub async fn update(&self) -> anyhow::Result<String> {
        match self {
            #[cfg(feature = "builtin-engine")]
            Engine::Builtin(b) => b.update().await,
            Engine::External(e) => e.update().await,
        }
    }

    pub async fn embed(&self, cfg: &EmbedConfig) -> anyhow::Result<EmbedStats> {
        match self {
            #[cfg(feature = "builtin-engine")]
            Engine::Builtin(b) => b.embed(cfg).await,
            Engine::External(e) => e.embed(cfg).await,
        }
    }

    pub async fn shutdown(&self) {
        #[cfg(feature = "builtin-engine")]
        if let Engine::Builtin(b) = self {
            b.shutdown().await;
        }
    }
}

/// Serialises updates: the watcher and the rescan timer can fire together.
static UPDATE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// One update cycle with logging and metrics (the watcher's action).
pub async fn run_update(engine: &Engine) {
    let _guard = UPDATE_LOCK.lock().await;
    let started = Instant::now();
    eprintln!("mademind: update triggered");
    match engine.update().await {
        Ok(summary) => {
            let dur = started.elapsed().as_secs_f64();
            eprintln!("mademind: update ok in {dur:.2}s — {summary}");
            metric_add("mademind_update_cycles_total", &[("result", "ok")], 1.0);
            metric_set("mademind_update_last_duration_seconds", &[], dur);
            metric_set(
                "mademind_update_last_success_timestamp_seconds",
                &[],
                unix_now() as f64,
            );
        }
        Err(e) => {
            metric_add("mademind_update_cycles_total", &[("result", "failed")], 1.0);
            eprintln!("mademind: update failed: {e:#}");
        }
    }
}

/// Re-index every `minutes`, for mounts that deliver no file events (e.g.
/// Docker/Podman on macOS). Updates are incremental, so a quiet tick is cheap.
pub async fn run_rescan_loop(engine: Arc<Engine>, minutes: u64) {
    eprintln!("mademind: rescan loop: every {minutes}min");
    let period = Duration::from_secs(minutes * 60);
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        run_update(&engine).await;
    }
}

/// Longest pause between embed runs that keep having errors (unless
/// `interval_minutes` is longer).
const MAX_EMBED_BACKOFF: Duration = Duration::from_secs(2 * 3600);

/// Pause before the next embed run: the interval (at least a minute), doubled
/// for each run in a row that had errors. Such a run may have kept the CPU busy
/// for half an hour, and the next one will likely go the same way.
fn embed_pause(interval_minutes: u64, bad_runs: u32) -> Duration {
    let interval = Duration::from_secs(interval_minutes.max(1).saturating_mul(60));
    interval
        .saturating_mul(1 << bad_runs.min(16))
        .min(MAX_EMBED_BACKOFF.max(interval))
}

/// One embed run with logging and metrics; true if it had no errors.
async fn run_embed(engine: &Engine, cfg: &EmbedConfig) -> bool {
    let started = Instant::now();
    match engine.embed(cfg).await {
        Ok(stats) => record_embed(&stats, started.elapsed()),
        Err(e) => {
            metric_add("mademind_embed_cycles_total", &[("result", "failed")], 1.0);
            eprintln!("mademind: embed failed: {e:#}");
            false
        }
    }
}

fn record_embed(stats: &EmbedStats, took: Duration) -> bool {
    let dur = took.as_secs_f64();
    let clean = stats.errors == 0;
    let result = if clean { "ok" } else { "partial" };
    eprintln!("mademind: embed {result} in {dur:.1}s — {}", stats.summary);
    metric_add("mademind_embed_cycles_total", &[("result", result)], 1.0);
    metric_add("mademind_embed_errors_total", &[], stats.errors as f64);
    metric_set("mademind_embed_last_duration_seconds", &[], dur);
    if clean {
        metric_set(
            "mademind_embed_last_success_timestamp_seconds",
            &[],
            unix_now() as f64,
        );
    }
    if let Some(c) = stats.chunks {
        metric_add("mademind_embed_chunks_total", &[], c as f64);
    }
    if let Some(d) = stats.docs {
        metric_add("mademind_embed_documents_total", &[], d as f64);
    }
    clean
}

/// Embed every `interval_minutes`, after `boot_delay_seconds`; less often while
/// runs have errors.
pub async fn run_embed_loop(engine: Arc<Engine>, cfg: EmbedConfig) {
    if !cfg.enabled {
        eprintln!("mademind: embed loop disabled by config");
        return;
    }
    eprintln!(
        "mademind: embed loop: every {}min, boot delay {}s",
        cfg.interval_minutes.max(1),
        cfg.boot_delay_seconds
    );
    tokio::time::sleep(Duration::from_secs(cfg.boot_delay_seconds)).await;
    let mut bad_runs = 0;
    loop {
        bad_runs = match run_embed(&engine, &cfg).await {
            true => 0,
            false => bad_runs + 1,
        };
        let pause = embed_pause(cfg.interval_minutes, bad_runs);
        if bad_runs > 0 {
            eprintln!(
                "mademind: next embed run in {}min ({bad_runs} in a row with errors)",
                pause.as_secs() / 60
            );
        }
        tokio::time::sleep(pause).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embed_pause_backs_off_and_never_spins() {
        let minutes = |interval, bad| embed_pause(interval, bad).as_secs() / 60;
        assert_eq!(minutes(10, 0), 10);
        assert_eq!(minutes(10, 1), 20);
        assert_eq!(minutes(10, 3), 80);
        assert_eq!(minutes(10, 4), 120);
        assert_eq!(minutes(10, u32::MAX), 120);
        assert_eq!(minutes(300, 0), 300);
        assert_eq!(minutes(300, 5), 300, "never sooner than the interval");
        assert_eq!(minutes(0, 0), 1);
        assert!(embed_pause(u64::MAX, 9) >= MAX_EMBED_BACKOFF);
    }

    #[test]
    fn embed_errors_are_counted_and_not_a_success() {
        let stats = |errors| EmbedStats {
            chunks: Some(5),
            docs: Some(1),
            errors,
            summary: String::new(),
        };
        assert!(record_embed(&stats(0), Duration::ZERO));
        assert!(!record_embed(&stats(7), Duration::ZERO));
        let m = crate::metrics::metrics_render();
        assert!(
            m.contains("mademind_embed_cycles_total{result=\"ok\"} 1\n"),
            "{m}"
        );
        assert!(m.contains("mademind_embed_cycles_total{result=\"partial\"} 1\n"));
        assert!(m.contains("mademind_embed_errors_total 7\n"));
    }
}
