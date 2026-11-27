use anyhow::{Context, Result, bail};
use serde_json::Value;
use sqlx::{AssertSqlSafe, FromRow, PgPool};
use std::{
    collections::BTreeSet,
    env,
    future::Future,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::task::JoinSet;
use tracing::{error, info, warn};

const DEFAULT_SYNC_INTERVAL_SECS: u64 = 900;
const SYNC_INTERVAL_ENV: &str = "CRYPTO_NAV_LIVE_SYNC_SECS";
const AUTO_RECONCILE_ENV: &str = "CRYPTO_NAV_AUTO_RECONCILE";
const ALIGNMENT_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const DEFAULT_REDIS_CLI: &str = "/usr/bin/redis-cli";
const DEFAULT_REDIS_HOST: &str = "127.0.0.1";
const DEFAULT_REDIS_PORT: &str = "6379";
const DEFAULT_REDIS_DB: &str = "0";
const FR_ONLINE_LISTS: [&str; 5] = [
    "dump_symbols",
    "pos_dump_symbols",
    "fwd_trade_symbols",
    "bwd_trade_symbols",
    "unimmr_close_symbols",
];
const INTRA_ONLINE_LISTS: [&str; 3] = ["dump_symbols", "fwd_trade_symbols", "bwd_trade_symbols"];
const RECENT_TRADE_SYMBOL_LOOKBACK_MS: i64 = 24 * 60 * 60 * 1_000;
const DEFAULT_CTA_MANAGER_URL: &str = "http://127.0.0.1:18201";
const CTA_MANAGER_URL_ENV: &str = "CRYPTO_NAV_CTA_MANAGER_URL";
const CTA_BACKFILL_LOOKBACK_MS: i64 = 15 * 60 * 1_000;

#[derive(Clone, Debug)]
struct LiveHistoryConfig {
    sync_interval: Duration,
    auto_reconcile: bool,
    redis_cli: PathBuf,
    redis_host: String,
    redis_port: String,
    redis_db: String,
    sync_history: PathBuf,
    alignment_check: PathBuf,
    order_synthesis: PathBuf,
    cta_manager_url: String,
}

#[derive(Clone, Debug, FromRow)]
struct LiveHistoryStrategy {
    slug: String,
    db_schema: String,
    env_path: String,
    exchange: String,
    account_mode: String,
    strategy_kind: String,
    st_ms: i64,
    schedule_offset_minutes: i64,
}

#[derive(Debug)]
struct SyncReport {
    slug: String,
    symbol_count: usize,
    summaries: Vec<String>,
    alignment_summary: Option<String>,
    alignment_failure: Option<AlignmentFailure>,
    synthesis_summary: Option<String>,
    failures: Vec<String>,
}

#[derive(Debug, Clone)]
struct AlignmentFailure {
    reason: String,
    mismatch: bool,
}

pub fn spawn(pool: PgPool) -> Result<()> {
    let Some(config) = LiveHistoryConfig::from_env()? else {
        info!("live history sync disabled");
        return Ok(());
    };
    info!(
        sync_interval_secs = config.sync_interval.as_secs(),
        auto_reconcile = config.auto_reconcile,
        clock = "UTC",
        redis_host = %config.redis_host,
        redis_port = %config.redis_port,
        redis_db = %config.redis_db,
        "live account history sync enabled"
    );
    tokio::spawn(run(pool, config));
    Ok(())
}

impl LiveHistoryConfig {
    fn from_env() -> Result<Option<Self>> {
        let sync_interval_secs = env_u64(SYNC_INTERVAL_ENV, DEFAULT_SYNC_INTERVAL_SECS)?;
        if sync_interval_secs == 0 {
            return Ok(None);
        }
        if sync_interval_secs % 60 != 0 {
            bail!("{SYNC_INTERVAL_ENV} must be a whole number of UTC minutes");
        }
        let sync_history = env::var_os("CRYPTO_NAV_SYNC_HISTORY_BIN")
            .map(PathBuf::from)
            .unwrap_or(
                env::current_exe()
                    .context("resolve NAV server executable")?
                    .with_file_name("sync_history"),
            );
        let alignment_check = env::var_os("CRYPTO_NAV_ALIGNMENT_CHECK_BIN")
            .map(PathBuf::from)
            .unwrap_or(
                env::current_exe()
                    .context("resolve NAV server executable")?
                    .with_file_name("reconcile_rocksdb"),
            );
        let order_synthesis = env::var_os("CRYPTO_NAV_INTRA_ORDER_SYNC_BIN")
            .map(PathBuf::from)
            .unwrap_or(
                env::current_exe()
                    .context("resolve NAV server executable")?
                    .with_file_name("sync_intra_orders"),
            );
        let auto_reconcile = match env::var(AUTO_RECONCILE_ENV) {
            Ok(value) => parse_auto_reconcile(Some(&value))?,
            Err(env::VarError::NotPresent) => parse_auto_reconcile(None)?,
            Err(error) => return Err(error).with_context(|| format!("read {AUTO_RECONCILE_ENV}")),
        };
        Ok(Some(Self {
            sync_interval: Duration::from_secs(sync_interval_secs),
            auto_reconcile,
            redis_cli: env::var_os("CRYPTO_NAV_REDIS_CLI")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_REDIS_CLI)),
            redis_host: env::var("CRYPTO_NAV_REDIS_HOST")
                .unwrap_or_else(|_| DEFAULT_REDIS_HOST.to_string()),
            redis_port: env::var("CRYPTO_NAV_REDIS_PORT")
                .unwrap_or_else(|_| DEFAULT_REDIS_PORT.to_string()),
            redis_db: env::var("CRYPTO_NAV_REDIS_DB")
                .unwrap_or_else(|_| DEFAULT_REDIS_DB.to_string()),
            sync_history,
            alignment_check,
            order_synthesis,
            cta_manager_url: env::var(CTA_MANAGER_URL_ENV)
                .unwrap_or_else(|_| DEFAULT_CTA_MANAGER_URL.to_string()),
        }))
    }
}

async fn run(pool: PgPool, config: LiveHistoryConfig) {
    let strategies = loop {
        match load_strategies(&pool).await {
            Ok(strategies) if !strategies.is_empty() => break strategies,
            Ok(_) => warn!("no enabled strategies configured for live history sync"),
            Err(error) => error!(error = ?error, "load live history strategies failed"),
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
    };

    let interval_minutes = (config.sync_interval.as_secs() / 60) as i64;
    let mut tasks = JoinSet::new();
    for strategy in strategies {
        if strategy.schedule_offset_minutes >= interval_minutes {
            error!(
                strategy = %strategy.slug,
                offset_minutes = strategy.schedule_offset_minutes,
                interval_minutes,
                "live history schedule offset exceeds interval; strategy disabled"
            );
            continue;
        }
        let task_config = config.clone();
        tasks.spawn(run_strategy(pool.clone(), task_config, strategy));
    }

    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(()) => warn!("live history schedule task exited unexpectedly"),
            Err(error) => error!(error = ?error, "join live history schedule task failed"),
        }
    }
}

async fn run_strategy(pool: PgPool, config: LiveHistoryConfig, strategy: LiveHistoryStrategy) {
    loop {
        let (delay, next_sync_at_ms) = match delay_until_next_slot(
            SystemTime::now(),
            config.sync_interval,
            strategy.schedule_offset_minutes,
        ) {
            Ok(schedule) => schedule,
            Err(error) => {
                error!(strategy = %strategy.slug, error = ?error, "calculate live history schedule failed");
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
        };
        info!(
            strategy = %strategy.slug,
            exchange = %strategy.exchange,
            utc_offset_minutes = strategy.schedule_offset_minutes,
            next_sync_at_ms,
            "live history sync scheduled"
        );
        tokio::time::sleep(delay).await;

        let automatic_alignment_enabled = if config.auto_reconcile {
            match load_automatic_alignment_enabled(&pool, &strategy.slug).await {
                Ok(enabled) => enabled,
                Err(error) => {
                    warn!(
                        strategy = %strategy.slug,
                        error = ?error,
                        "load automatic alignment switch failed; skip alignment"
                    );
                    false
                }
            }
        } else {
            false
        };
        let recent_symbols = if uses_online_symbols(&strategy) {
            // CTA coverage uses the full stored symbol set, not just the recent
            // window: symbols missing from it are treated as undiscovered and
            // backfilled from their Manager-reported first fill.
            let loaded = if strategy.strategy_kind == "cta" {
                load_stored_trade_symbols(&pool, &strategy.db_schema).await
            } else {
                load_recent_trade_symbols(&pool, &strategy.db_schema).await
            };
            match loaded {
                Ok(symbols) => symbols,
                Err(error) => {
                    warn!(
                        strategy = %strategy.slug,
                        error = ?error,
                        "load recent trade symbols failed"
                    );
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        let task_config = config.clone();
        let task_strategy = strategy.clone();
        match tokio::task::spawn_blocking(move || {
            sync_strategy(
                &task_config,
                task_strategy,
                automatic_alignment_enabled,
                recent_symbols,
            )
        })
        .await
        {
            Ok(report) => {
                let failure_pool = pool.clone();
                if let Err(error) = disable_after_alignment_failure(
                    &report.slug,
                    report.alignment_failure.as_ref(),
                    move |slug, failure| async move {
                        persist_alignment_failure(&failure_pool, &slug, &failure).await
                    },
                )
                .await
                {
                    warn!(
                        strategy = %report.slug,
                        reason = report.alignment_failure.as_ref().map(|failure| failure.reason.as_str()).unwrap_or_default(),
                        error = ?error,
                        "persist automatic RocksDB alignment shutdown failed"
                    );
                }
                if report.failures.is_empty() {
                    info!(
                        strategy = %report.slug,
                        online_symbols = report.symbol_count,
                        summaries = %report.summaries.join("; "),
                        alignment = report.alignment_summary.as_deref().unwrap_or("not scheduled"),
                        synthesis = report.synthesis_summary.as_deref().unwrap_or("not scheduled"),
                        "live history sync complete"
                    );
                } else {
                    error!(
                        strategy = %report.slug,
                        failures = %report.failures.join("; "),
                        "live history strategy sync failed"
                    );
                }
            }
            Err(error) => {
                error!(strategy = %strategy.slug, error = ?error, "join live history strategy sync failed");
            }
        }
    }
}

fn delay_until_next_slot(
    now: SystemTime,
    interval: Duration,
    offset_minutes: i64,
) -> Result<(Duration, i64)> {
    let now_ms = i64::try_from(
        now.duration_since(UNIX_EPOCH)
            .context("system clock is before Unix epoch")?
            .as_millis(),
    )
    .context("system clock milliseconds overflow i64")?;
    let interval_ms =
        i64::try_from(interval.as_millis()).context("sync interval milliseconds overflow i64")?;
    let offset_ms = offset_minutes
        .checked_mul(60_000)
        .context("schedule offset milliseconds overflow")?;
    let elapsed = (now_ms - offset_ms).rem_euclid(interval_ms);
    let delay_ms = interval_ms - elapsed;
    let next_sync_at_ms = now_ms
        .checked_add(delay_ms)
        .context("next sync timestamp overflow")?;
    Ok((Duration::from_millis(delay_ms as u64), next_sync_at_ms))
}

async fn load_automatic_alignment_enabled(pool: &PgPool, slug: &str) -> Result<bool> {
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT automatic_enabled FROM rocksdb_alignment_status WHERE strategy_slug=$1",
    )
    .bind(slug)
    .fetch_optional(pool)
    .await
    .context("load automatic RocksDB alignment switch")?
    .unwrap_or(true))
}

async fn persist_alignment_failure(
    pool: &PgPool,
    slug: &str,
    failure: &AlignmentFailure,
) -> Result<()> {
    let message = failure.reason.chars().take(1_000).collect::<String>();
    let state = if failure.mismatch {
        "mismatch"
    } else {
        "failed"
    };
    sqlx::query(
        "INSERT INTO rocksdb_alignment_status \
         (strategy_slug,state,phase,progress_percent,updated_at,completed_at,\
          automatic_enabled,automatic_updated_at,message) \
         VALUES ($1,$2,'complete',100,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,\
                 FALSE,CURRENT_TIMESTAMP,$3) \
         ON CONFLICT (strategy_slug) DO UPDATE SET \
           automatic_enabled=FALSE,automatic_updated_at=CURRENT_TIMESTAMP,\
           state=EXCLUDED.state,\
           phase='complete',progress_percent=100,updated_at=CURRENT_TIMESTAMP,\
           completed_at=CURRENT_TIMESTAMP,\
           message=CASE WHEN EXCLUDED.state='mismatch' AND rocksdb_alignment_status.state='mismatch' \
                        THEN rocksdb_alignment_status.message ELSE EXCLUDED.message END",
    )
    .bind(slug)
    .bind(state)
    .bind(message)
    .execute(pool)
    .await
    .context("disable automatic RocksDB alignment after failure")?;
    Ok(())
}

async fn disable_after_alignment_failure<F, Fut>(
    slug: &str,
    failure: Option<&AlignmentFailure>,
    persist: F,
) -> Result<()>
where
    F: FnOnce(String, AlignmentFailure) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    if let Some(failure) = failure {
        persist(slug.to_owned(), failure.clone()).await?;
        warn!(
            strategy = slug,
            reason = failure.reason,
            "automatic RocksDB alignment disabled after failure"
        );
    }
    Ok(())
}

async fn load_strategies(pool: &PgPool) -> Result<Vec<LiveHistoryStrategy>> {
    sqlx::query_as(
        r#"SELECT s.slug, s.db_schema, s.env_path, s.exchange, s.account_mode, s.strategy_kind,
                  s.st_ms,
                  (ROW_NUMBER() OVER (
                    PARTITION BY s.exchange ORDER BY s.sort_order, s.slug
                  ) - 1)::bigint AS schedule_offset_minutes
           FROM strategy_envs s
           WHERE enabled
             AND (
               (host = 'local' AND exchange = 'binance' AND strategy_kind = 'funding_rate')
               OR (host = 'local' AND account_mode = 'rapidx')
               OR slug IN (
                 'binance-intra-arb01',
                 'binance_mm_alpha',
                 'binance_exec_trade01',
                 'binance_exec_trade02',
                 'bybit_mm_alpha',
                 'okex_mm_83777',
                 'bybit-intra-arb01',
                 'bybit-intra-arb02',
                 'bybit_fr_arb01',
                 'bybit_fr_arb02',
                 'bitget_fr_arb01',
                 'bitget_fr_arb02',
                 'bitget_fr_arb03',
                 'gate_fr_arb01',
                 'gate_fr_arb02',
                 'gate_fr_arb03',
                 'gate_fr_arb04'
               )
             )
           ORDER BY exchange, schedule_offset_minutes"#,
    )
    .fetch_all(pool)
    .await
    .context("query live history strategies")
}

fn sync_strategy(
    config: &LiveHistoryConfig,
    strategy: LiveHistoryStrategy,
    automatic_alignment_enabled: bool,
    recent_symbols: Vec<String>,
) -> SyncReport {
    let mut failures = Vec::new();
    let mut summaries = Vec::new();
    let needs_online_symbols = uses_online_symbols(&strategy);
    let symbols = if needs_online_symbols {
        let online = if strategy.strategy_kind == "cta" {
            match load_cta_manager_symbols(config, &strategy) {
                Ok(entries) => {
                    if !recent_symbols.is_empty() {
                        backfill_cta_symbols(
                            config,
                            &strategy,
                            &entries,
                            &recent_symbols,
                            &mut summaries,
                        );
                    }
                    entries.into_iter().map(|entry| entry.symbol).collect()
                }
                Err(error) => {
                    warn!(
                        strategy = %strategy.slug,
                        error = ?error,
                        "load CTA Manager symbols failed"
                    );
                    Vec::new()
                }
            }
        } else {
            match load_online_symbols(config, &strategy) {
                Ok(symbols) => symbols,
                Err(error) => {
                    warn!(
                        strategy = %strategy.slug,
                        error = ?error,
                        "load online symbols failed"
                    );
                    Vec::new()
                }
            }
        };
        let symbols = if strategy.strategy_kind == "cta" {
            // Manager already reports canonical contract symbols; the online
            // normalizer would corrupt non-ASCII names such as 牛来USDT.
            merge_cta_symbols(online.iter().cloned(), recent_symbols.iter().cloned())
        } else {
            merge_trade_symbols(online.iter().cloned(), recent_symbols)
        };
        if symbols.is_empty() {
            warn!(strategy = %strategy.slug, "online symbol union is empty; skip live trades");
        } else if symbols.len() > online.len() {
            info!(
                strategy = %strategy.slug,
                online_symbols = online.len(),
                trade_symbols = symbols.len(),
                "including recently traded symbols missing from online lists"
            );
        }
        symbols
    } else {
        Vec::new()
    };

    let trades_succeeded = if !needs_online_symbols || !symbols.is_empty() {
        match run_incremental_or_bootstrap(config, &strategy.slug, "trades", &symbols) {
            Ok(summary) => {
                summaries.push(summary);
                true
            }
            Err(error) => {
                failures.push(format!("trades: {error:#}"));
                false
            }
        }
    } else {
        false
    };

    for dataset in account_datasets(&strategy) {
        match run_incremental_or_bootstrap(config, &strategy.slug, dataset, &[]) {
            Ok(summary) => summaries.push(summary),
            Err(error) => failures.push(format!("{dataset}: {error:#}")),
        }
    }

    let mut alignment_succeeded = false;
    let mut alignment_failure = None;
    let alignment_summary = if trades_succeeded
        && alignment_check_enabled(&strategy.slug, automatic_alignment_enabled)
    {
        match run_alignment_check(config, &strategy.slug) {
            Ok(summary) => {
                alignment_succeeded = true;
                Some(summary)
            }
            Err(error) => {
                warn!(
                    strategy = %strategy.slug,
                    reason = error.reason,
                    "automatic RocksDB alignment check failed"
                );
                let summary = format!("failed: {}", error.reason);
                alignment_failure = Some(error);
                Some(summary)
            }
        }
    } else {
        None
    };

    let synthesis_summary = if alignment_succeeded && order_synthesis_enabled(&strategy.slug) {
        match run_order_synthesis(config, &strategy.slug) {
            Ok(summary) => Some(summary),
            Err(error) => {
                warn!(
                    strategy = %strategy.slug,
                    error = ?error,
                    "automatic intra order synthesis failed"
                );
                failures.push(format!("order synthesis: {error:#}"));
                Some(format!("failed: {error:#}"))
            }
        }
    } else {
        None
    };

    SyncReport {
        slug: strategy.slug,
        symbol_count: symbols.len(),
        summaries,
        alignment_summary,
        alignment_failure,
        synthesis_summary,
        failures,
    }
}

fn alignment_check_enabled(slug: &str, automatic_enabled: bool) -> bool {
    automatic_enabled
        && matches!(
            slug,
            "binance_mm_alpha"
                | "bybit_mm_alpha"
                | "binance-intra-arb01"
                | "bybit-intra-arb01"
                | "bybit-intra-arb02"
        )
}

fn order_synthesis_enabled(slug: &str) -> bool {
    matches!(
        slug,
        "binance-intra-arb01" | "bybit-intra-arb01" | "bybit-intra-arb02"
    )
}

fn uses_online_symbols(strategy: &LiveHistoryStrategy) -> bool {
    // RapidX executions are portfolio-scoped, so no online symbol discovery
    // or per-symbol backfill is needed; the LTP history covers every leg.
    strategy.exchange == "binance"
        && strategy.strategy_kind != "market_making"
        && strategy.account_mode != "rapidx"
}

#[derive(Debug, serde::Deserialize)]
struct CtaManagerSymbolsResponse {
    #[serde(default)]
    sources: Vec<CtaManagerSourceSymbols>,
}

#[derive(Debug, serde::Deserialize)]
struct CtaManagerSourceSymbols {
    source_id: String,
    #[serde(default)]
    symbols: Vec<CtaManagerSymbol>,
}

#[derive(Debug, serde::Deserialize)]
struct CtaManagerSymbol {
    symbol: String,
    first_fill_ts_us: Option<i64>,
}

fn load_cta_manager_symbols(
    config: &LiveHistoryConfig,
    strategy: &LiveHistoryStrategy,
) -> Result<Vec<CtaManagerSymbol>> {
    let url = format!(
        "{}/api/symbols?sourceIds={}",
        config.cta_manager_url.trim_end_matches('/'),
        strategy.slug
    );
    let response = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .context("build CTA Manager symbols client")?
        .get(&url)
        .send()
        .with_context(|| format!("query CTA Manager symbols at {url}"))?
        .error_for_status()
        .with_context(|| format!("CTA Manager symbols at {url} failed"))?
        .json::<CtaManagerSymbolsResponse>()
        .with_context(|| format!("parse CTA Manager symbols from {url}"))?;
    Ok(response
        .sources
        .into_iter()
        .filter(|source| source.source_id == strategy.slug)
        .flat_map(|source| source.symbols)
        .collect())
}

fn backfill_cta_symbols(
    config: &LiveHistoryConfig,
    strategy: &LiveHistoryStrategy,
    entries: &[CtaManagerSymbol],
    stored_symbols: &[String],
    summaries: &mut Vec<String>,
) {
    let stored = stored_symbols
        .iter()
        .map(|symbol| symbol.as_str())
        .collect::<BTreeSet<_>>();
    for entry in entries {
        let symbol = entry.symbol.trim();
        if symbol.is_empty() || stored.contains(symbol) {
            continue;
        }
        match run_cta_symbol_backfill(config, strategy, symbol, entry.first_fill_ts_us) {
            Ok(summary) => {
                info!(
                    strategy = %strategy.slug,
                    symbol,
                    "backfilled newly discovered CTA symbol"
                );
                summaries.push(format!("backfill {symbol}: {summary}"));
            }
            Err(error) => {
                warn!(
                    strategy = %strategy.slug,
                    symbol,
                    error = ?error,
                    "CTA symbol backfill failed; retried while it remains unstored"
                );
            }
        }
    }
}

fn run_cta_symbol_backfill(
    config: &LiveHistoryConfig,
    strategy: &LiveHistoryStrategy,
    symbol: &str,
    first_fill_ts_us: Option<i64>,
) -> Result<String> {
    let mut command = Command::new(&config.sync_history);
    command.args([
        "--strategy",
        &strategy.slug,
        "--dataset",
        "trades",
        "--symbol",
        symbol,
        // A single-symbol backfill must not advance the shared trades
        // watermark; the incremental scan would then skip other symbols.
        "--no-advance-watermark",
    ]);
    match first_fill_ts_us.filter(|ts| *ts > 0) {
        Some(ts_us) => {
            let start_ms = (ts_us / 1_000)
                .saturating_sub(CTA_BACKFILL_LOOKBACK_MS)
                .max(strategy.st_ms);
            command.arg("--start-ms").arg(start_ms.to_string());
        }
        None => {
            command.arg("--full");
        }
    }
    let output = command.output().with_context(|| {
        format!(
            "run {} for {} CTA symbol {symbol}",
            config.sync_history.display(),
            strategy.slug
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "{} exited with {}: {}",
            config.sync_history.display(),
            output.status,
            stderr.trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("completed")
        .trim()
        .to_string())
}

fn merge_cta_symbols(
    online: impl IntoIterator<Item = String>,
    stored: impl IntoIterator<Item = String>,
) -> Vec<String> {
    let mut symbols = BTreeSet::new();
    for symbol in online.into_iter().chain(stored) {
        let trimmed = symbol.trim();
        if !trimmed.is_empty() {
            symbols.insert(trimmed.to_string());
        }
    }
    symbols.into_iter().collect()
}

fn run_alignment_check(
    config: &LiveHistoryConfig,
    slug: &str,
) -> std::result::Result<String, AlignmentFailure> {
    run_alignment_check_with_timeout(config, slug, ALIGNMENT_TIMEOUT)
}

fn run_alignment_check_with_timeout(
    config: &LiveHistoryConfig,
    slug: &str,
    timeout: Duration,
) -> std::result::Result<String, AlignmentFailure> {
    let mut command = tokio::process::Command::new(&config.alignment_check);
    command
        .args(["--strategy", slug, "--skip-sync", "--cleanup-on-success"])
        .kill_on_drop(true);
    let output = tokio::runtime::Handle::current()
        .block_on(async { tokio::time::timeout(timeout, command.output()).await })
        .map_err(|_| AlignmentFailure {
            reason: format!(
                "{} timed out after {} seconds for {slug}",
                config.alignment_check.display(),
                timeout.as_secs()
            ),
            mismatch: false,
        })?
        .map_err(|error| AlignmentFailure {
            reason: format!(
                "run {} for {slug}: {error}",
                config.alignment_check.display()
            ),
            mismatch: false,
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mismatch = stdout
            .lines()
            .any(|line| line.starts_with(&format!("{slug}: aligned=false ")));
        return Err(AlignmentFailure {
            reason: format!(
                "{} exited with {}: stdout={} stderr={}",
                config.alignment_check.display(),
                output.status,
                stdout.trim(),
                stderr.trim()
            ),
            mismatch,
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("completed")
        .trim()
        .to_string())
}

fn run_order_synthesis(config: &LiveHistoryConfig, slug: &str) -> Result<String> {
    let output = Command::new(&config.order_synthesis)
        .args(["--strategy", slug])
        .output()
        .with_context(|| format!("run {} for {slug}", config.order_synthesis.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "{} exited with {}: {}",
            config.order_synthesis.display(),
            output.status,
            stderr.trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("completed")
        .trim()
        .to_string())
}

fn account_datasets(strategy: &LiveHistoryStrategy) -> &'static [&'static str] {
    if strategy.account_mode == "rapidx" {
        // RapidX statements carry funding and interest; executions sync via
        // the trades dataset and no liquidation history endpoint exists.
        return &["funding", "interest"];
    }
    match (strategy.exchange.as_str(), strategy.strategy_kind.as_str()) {
        ("binance", "funding_rate") | ("gate", "funding_rate") => {
            &["funding", "interest", "liquidations"]
        }
        ("bitget" | "bybit", "funding_rate") => &["funding", "interest"],
        ("binance", "intra_exchange") => &["funding", "interest"],
        ("bybit", "intra_exchange") => &["funding", "interest"],
        ("okx" | "okex", "market_making") => &["funding"],
        _ => &[],
    }
}

fn run_incremental_or_bootstrap(
    config: &LiveHistoryConfig,
    slug: &str,
    dataset: &str,
    symbols: &[String],
) -> Result<String> {
    match run_sync_history(config, slug, dataset, symbols, false) {
        Ok(summary) => Ok(summary),
        Err(error)
            if error
                .chain()
                .any(|cause| cause.to_string().contains("is not initialized")) =>
        {
            warn!(
                strategy = slug,
                dataset, "history dataset is empty; initialize from st_ms"
            );
            run_sync_history(config, slug, dataset, symbols, true)
        }
        Err(error) => Err(error),
    }
}

fn run_sync_history(
    config: &LiveHistoryConfig,
    slug: &str,
    dataset: &str,
    symbols: &[String],
    full: bool,
) -> Result<String> {
    let mut command = Command::new(&config.sync_history);
    command.args(["--strategy", slug, "--dataset", dataset]);
    if full {
        command.arg("--full");
    }
    for symbol in symbols {
        command.args(["--symbol", symbol]);
    }
    let output = command.output().with_context(|| {
        format!(
            "run {} for {slug} dataset={dataset}",
            config.sync_history.display()
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "{} exited with {}: {}",
            config.sync_history.display(),
            output.status,
            stderr.trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("completed")
        .trim()
        .to_string())
}

async fn load_recent_trade_symbols(pool: &PgPool, schema: &str) -> Result<Vec<String>> {
    if !valid_schema(schema) {
        bail!("invalid strategy schema: {schema}");
    }
    let time_column = sqlx::query_scalar::<_, String>(
        "SELECT column_name FROM information_schema.columns \
         WHERE table_schema=$1 AND table_name='trades' \
           AND column_name IN ('event_time_ms','ts') \
         ORDER BY CASE column_name WHEN 'event_time_ms' THEN 0 ELSE 1 END \
         LIMIT 1",
    )
    .bind(schema)
    .fetch_optional(pool)
    .await
    .context("detect trade timestamp column")?;
    let Some(time_column) = time_column else {
        return Ok(Vec::new());
    };
    if time_column != "event_time_ms" && time_column != "ts" {
        bail!("unexpected trade timestamp column {time_column}");
    }
    let now_ms = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock is before Unix epoch")?
            .as_millis(),
    )
    .context("current timestamp exceeds i64")?;
    let start_ms = now_ms.saturating_sub(RECENT_TRADE_SYMBOL_LOOKBACK_MS);
    let sql = format!(
        "SELECT DISTINCT symbol FROM {schema}.trades \
         WHERE {time_column} >= $1 AND symbol IS NOT NULL"
    );
    let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(sql.as_str()))
        .bind(start_ms)
        .fetch_all(pool)
        .await
        .with_context(|| format!("load recent trade symbols from {schema}.trades"))?;
    Ok(merge_trade_symbols(rows, std::iter::empty::<String>()))
}

fn merge_trade_symbols(
    online: impl IntoIterator<Item = String>,
    recent: impl IntoIterator<Item = String>,
) -> Vec<String> {
    let mut symbols = BTreeSet::new();
    for symbol in online.into_iter().chain(recent) {
        if let Some(normalized) = normalize_online_symbol(&symbol) {
            symbols.insert(normalized);
        }
    }
    symbols.into_iter().collect()
}

async fn load_stored_trade_symbols(pool: &PgPool, schema: &str) -> Result<Vec<String>> {
    if !valid_schema(schema) {
        bail!("invalid strategy schema: {schema}");
    }
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name FROM information_schema.tables \
         WHERE table_schema=$1 \
           AND table_name IN ('trades','trade_fills','funding','funding_fees','liquidations')",
    )
    .bind(schema)
    .fetch_all(pool)
    .await
    .context("detect stored symbol tables")?;
    let mut symbols = BTreeSet::new();
    for table in tables {
        let sql = format!("SELECT DISTINCT symbol FROM {schema}.{table} WHERE symbol IS NOT NULL");
        let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(sql.as_str()))
            .fetch_all(pool)
            .await
            .with_context(|| format!("load stored symbols from {schema}.{table}"))?;
        symbols.extend(rows);
    }
    Ok(symbols.into_iter().collect())
}

fn valid_schema(schema: &str) -> bool {
    let mut characters = schema.chars();
    characters
        .next()
        .is_some_and(|character| character.is_ascii_lowercase())
        && characters.all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_'
        })
}

fn load_online_symbols(
    config: &LiveHistoryConfig,
    strategy: &LiveHistoryStrategy,
) -> Result<Vec<String>> {
    let keys = online_symbol_keys(strategy)?;
    let output = Command::new(&config.redis_cli)
        .args([
            "-h",
            &config.redis_host,
            "-p",
            &config.redis_port,
            "-n",
            &config.redis_db,
            "--json",
            "MGET",
        ])
        .args(&keys)
        .output()
        .with_context(|| format!("run {}", config.redis_cli.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "redis MGET exited with {}: {}",
            output.status,
            stderr.trim()
        );
    }
    parse_redis_mget(&output.stdout)
}

fn online_symbol_keys(strategy: &LiveHistoryStrategy) -> Result<Vec<String>> {
    let prefix = Path::new(&strategy.env_path)
        .parent()
        .and_then(Path::file_name)
        .and_then(|value| value.to_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .with_context(|| format!("infer env prefix from {}", strategy.env_path))?
        .to_ascii_lowercase();
    let exchange = strategy.exchange.trim().to_ascii_lowercase();
    if exchange.is_empty() {
        bail!("empty exchange for {}", strategy.slug);
    }
    let (namespace, suffix, lists): (&str, String, &[&str]) = match strategy.strategy_kind.as_str()
    {
        "funding_rate" => (
            "fr",
            format!("{exchange}-margin_{exchange}-futures"),
            &FR_ONLINE_LISTS,
        ),
        "intra_exchange" => ("intra", exchange, &INTRA_ONLINE_LISTS),
        value => bail!("unsupported online symbol strategy kind: {value}"),
    };
    Ok(lists
        .iter()
        .map(|list| format!("{prefix}:{namespace}_{list}:{suffix}"))
        .collect())
}

fn parse_redis_mget(stdout: &[u8]) -> Result<Vec<String>> {
    let values: Vec<Option<String>> =
        serde_json::from_slice(stdout).context("parse redis-cli JSON MGET response")?;
    let mut symbols = BTreeSet::new();
    for raw in values.into_iter().flatten() {
        let list: Vec<Value> =
            serde_json::from_str(&raw).context("parse online symbol Redis JSON list")?;
        for value in list {
            let text = value
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| value.to_string());
            if let Some(symbol) = normalize_online_symbol(&text) {
                symbols.insert(symbol);
            }
        }
    }
    Ok(symbols.into_iter().collect())
}

fn normalize_online_symbol(value: &str) -> Option<String> {
    let mut text = value.trim().to_ascii_uppercase();
    if text.is_empty() {
        return None;
    }
    if let Some((head, _)) = text.split_once('@') {
        text = head.trim().to_string();
    }
    let canonical = text.replace(['_', '/'], "-");
    let asset = if let Some(stripped) = canonical.strip_suffix("-USDT-SWAP") {
        stripped.to_string()
    } else if let Some(index) = canonical.find("-USDT-") {
        canonical[..index].to_string()
    } else if let Some(stripped) = canonical.strip_suffix("-USDT") {
        stripped.to_string()
    } else {
        let cleaned = clean_symbol_text(&canonical);
        if cleaned.ends_with("USDT") && cleaned.len() > "USDT".len() {
            cleaned[..cleaned.len() - "USDT".len()].to_string()
        } else {
            cleaned
        }
    };
    let asset = clean_symbol_text(&asset);
    (!asset.is_empty()).then(|| format!("{asset}USDT"))
}

fn clean_symbol_text(value: &str) -> String {
    value.chars().filter(char::is_ascii_alphanumeric).collect()
}

fn env_u64(name: &str, default: u64) -> Result<u64> {
    match env::var(name) {
        Ok(value) => value
            .parse::<u64>()
            .with_context(|| format!("parse {name} as non-negative seconds")),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(error).with_context(|| format!("read {name}")),
    }
}

fn parse_auto_reconcile(value: Option<&str>) -> Result<bool> {
    match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        None | Some("true" | "1" | "on" | "yes") => Ok(true),
        Some("false" | "0" | "off" | "no") => Ok(false),
        Some(_) => bail!("{AUTO_RECONCILE_ENV} must be true/1/on/yes or false/0/off/no"),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        env, fs,
        os::unix::fs::PermissionsExt,
        path::PathBuf,
        sync::{
            Arc, Mutex,
            atomic::{AtomicU64, Ordering},
        },
        time::{Duration, UNIX_EPOCH},
    };

    use sqlx::postgres::PgPoolOptions;

    use super::{
        AlignmentFailure, CtaManagerSymbol, CtaManagerSymbolsResponse, LiveHistoryConfig,
        LiveHistoryStrategy, account_datasets, alignment_check_enabled, delay_until_next_slot,
        disable_after_alignment_failure, load_automatic_alignment_enabled, merge_cta_symbols,
        merge_trade_symbols, normalize_online_symbol, online_symbol_keys, order_synthesis_enabled,
        parse_auto_reconcile, parse_redis_mget, persist_alignment_failure,
        run_alignment_check_with_timeout, sync_strategy, uses_online_symbols,
    };

    static NEXT_SCRIPT_ID: AtomicU64 = AtomicU64::new(0);

    struct TestScript(PathBuf);

    impl TestScript {
        fn new(contents: &str) -> Self {
            let id = NEXT_SCRIPT_ID.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "crypto_nav_alignment_test_{}_{}",
                std::process::id(),
                id
            ));
            fs::write(&path, contents).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            Self(path)
        }
    }

    impl Drop for TestScript {
        fn drop(&mut self) {
            fs::remove_file(&self.0).unwrap();
        }
    }

    fn test_config(alignment_check: PathBuf) -> LiveHistoryConfig {
        LiveHistoryConfig {
            sync_interval: Duration::from_secs(900),
            auto_reconcile: true,
            redis_cli: PathBuf::from("/bin/true"),
            redis_host: "127.0.0.1".into(),
            redis_port: "6379".into(),
            redis_db: "0".into(),
            sync_history: PathBuf::from("/bin/true"),
            alignment_check,
            order_synthesis: PathBuf::from("/bin/true"),
            cta_manager_url: String::new(),
        }
    }

    async fn test_sync(alignment_check: PathBuf, enabled: bool) -> super::SyncReport {
        tokio::task::spawn_blocking(move || {
            sync_strategy(
                &test_config(alignment_check),
                strategy("binance_mm_alpha", "binance", "market_making"),
                enabled,
                Vec::new(),
            )
        })
        .await
        .unwrap()
    }

    fn strategy(slug: &str, exchange: &str, strategy_kind: &str) -> LiveHistoryStrategy {
        LiveHistoryStrategy {
            slug: slug.to_string(),
            db_schema: slug.replace('-', "_"),
            env_path: format!("/home/ubuntu/{slug}/env.sh"),
            exchange: exchange.to_string(),
            account_mode: "unified".to_string(),
            strategy_kind: strategy_kind.to_string(),
            st_ms: 1_000,
            schedule_offset_minutes: 0,
        }
    }

    #[test]
    fn aligns_schedules_to_fixed_utc_slots() {
        let now = UNIX_EPOCH + Duration::from_secs(8 * 3600 + 7 * 60 + 30);
        let (base_delay, base_next) =
            delay_until_next_slot(now, Duration::from_secs(900), 0).unwrap();
        assert_eq!(base_delay, Duration::from_secs(7 * 60 + 30));
        assert_eq!(base_next, (8 * 3600 + 15 * 60) * 1_000);

        let (staggered_delay, staggered_next) =
            delay_until_next_slot(now, Duration::from_secs(900), 1).unwrap();
        assert_eq!(staggered_delay, Duration::from_secs(8 * 60 + 30));
        assert_eq!(staggered_next, (8 * 3600 + 16 * 60) * 1_000);
    }

    #[test]
    fn builds_mkt_signal_fr_online_keys() {
        let strategy = strategy("binance_fr_arb02", "binance", "funding_rate");
        assert_eq!(
            online_symbol_keys(&strategy).unwrap(),
            vec![
                "binance_fr_arb02:fr_dump_symbols:binance-margin_binance-futures",
                "binance_fr_arb02:fr_pos_dump_symbols:binance-margin_binance-futures",
                "binance_fr_arb02:fr_fwd_trade_symbols:binance-margin_binance-futures",
                "binance_fr_arb02:fr_bwd_trade_symbols:binance-margin_binance-futures",
                "binance_fr_arb02:fr_unimmr_close_symbols:binance-margin_binance-futures",
            ]
        );
    }

    #[test]
    fn builds_mkt_signal_intra_online_keys() {
        let strategy = strategy("binance-intra-arb01", "binance", "intra_exchange");
        assert_eq!(
            online_symbol_keys(&strategy).unwrap(),
            vec![
                "binance-intra-arb01:intra_dump_symbols:binance",
                "binance-intra-arb01:intra_fwd_trade_symbols:binance",
                "binance-intra-arb01:intra_bwd_trade_symbols:binance",
            ]
        );
    }

    #[test]
    fn selects_supported_account_datasets() {
        assert_eq!(
            account_datasets(&strategy(
                "binance-intra-arb01",
                "binance",
                "intra_exchange"
            )),
            ["funding", "interest"]
        );
        assert_eq!(
            account_datasets(&strategy("bybit-intra-arb01", "bybit", "intra_exchange")),
            ["funding", "interest"]
        );
        assert_eq!(
            account_datasets(&strategy("bybit_fr_arb01", "bybit", "funding_rate")),
            ["funding", "interest"]
        );
        assert_eq!(
            account_datasets(&strategy("gate_fr_arb01", "gate", "funding_rate")),
            ["funding", "interest", "liquidations"]
        );
        assert_eq!(
            account_datasets(&strategy("bitget_fr_arb01", "bitget", "funding_rate")),
            ["funding", "interest"]
        );
        assert_eq!(
            account_datasets(&strategy("bitget_fr_arb02", "bitget", "funding_rate")),
            ["funding", "interest"]
        );
        assert_eq!(
            account_datasets(&strategy("okex_mm_83777", "okx", "market_making")),
            ["funding"]
        );
        let mut rapidx = strategy("binance_cta_rx01", "binance", "cta");
        rapidx.account_mode = "rapidx".to_string();
        assert_eq!(account_datasets(&rapidx), ["funding", "interest"]);
    }

    #[test]
    fn limits_alignment_checks_to_reconciled_accounts() {
        assert!(alignment_check_enabled("binance_mm_alpha", true));
        assert!(alignment_check_enabled("bybit_mm_alpha", true));
        assert!(!alignment_check_enabled("bybit_mm_alpha", false));
        assert!(alignment_check_enabled("binance-intra-arb01", true));
        assert!(alignment_check_enabled("bybit-intra-arb01", true));
        assert!(alignment_check_enabled("bybit-intra-arb02", true));
        assert!(!alignment_check_enabled("binance_fr_arb03", true));
        assert!(!alignment_check_enabled("okex_mm_83777", true));
    }

    #[test]
    fn auto_reconcile_defaults_on_and_accepts_explicit_off_values() {
        assert!(parse_auto_reconcile(None).unwrap());
        for value in ["false", "0", "off", "no", " FALSE "] {
            assert!(!parse_auto_reconcile(Some(value)).unwrap());
        }
        assert!(parse_auto_reconcile(Some("yes")).unwrap());
        assert!(parse_auto_reconcile(Some("unexpected")).is_err());
    }

    #[tokio::test]
    async fn mismatch_and_execution_failure_disable_and_record_the_strategy() {
        let mismatch_script = TestScript::new(
            "#!/bin/sh\necho 'binance_mm_alpha: aligned=false groups=1 mismatches=1 end=0 advanced=false'\nexit 1\n",
        );
        let persisted = Arc::new(Mutex::new(HashMap::from([(
            "binance_mm_alpha".to_string(),
            true,
        )])));
        for (path, mismatch) in [
            (mismatch_script.0.clone(), true),
            (PathBuf::from("/bin/false"), false),
        ] {
            let report = test_sync(path, true).await;
            let failure = report.alignment_failure.as_ref().unwrap();
            assert_eq!(failure.mismatch, mismatch);
            let saved = persisted.clone();
            disable_after_alignment_failure(
                &report.slug,
                Some(failure),
                move |slug, failure| async move {
                    assert!(!failure.reason.is_empty());
                    saved.lock().unwrap().insert(slug, false);
                    Ok(())
                },
            )
            .await
            .unwrap();
        }
        assert!(!persisted.lock().unwrap()["binance_mm_alpha"]);
    }

    #[tokio::test]
    async fn successful_alignment_does_not_disable_automatic_checks() {
        let report = test_sync(PathBuf::from("/bin/true"), true).await;
        assert!(report.alignment_failure.is_none());
        disable_after_alignment_failure(
            &report.slug,
            report.alignment_failure.as_ref(),
            |_, _| async { panic!("successful alignment must not persist a shutdown") },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn disabled_strategy_does_not_run_alignment_check() {
        let report = test_sync(PathBuf::from("/bin/false"), false).await;
        assert!(report.alignment_summary.is_none());
        assert!(report.alignment_failure.is_none());
    }

    #[tokio::test]
    async fn timed_out_alignment_is_an_execution_failure() {
        let script = TestScript::new("#!/bin/sh\nexec sleep 5\n");
        let config = test_config(script.0.clone());
        let failure = tokio::task::spawn_blocking(move || {
            run_alignment_check_with_timeout(&config, "binance_mm_alpha", Duration::from_millis(50))
                .unwrap_err()
        })
        .await
        .unwrap();
        assert!(!failure.mismatch);
        assert!(failure.reason.contains("timed out"));
    }

    #[tokio::test]
    async fn alignment_failure_is_persisted_in_the_existing_status_table() {
        let Ok(url) = env::var("CRYPTO_NAV_TEST_DATABASE_URL") else {
            return;
        };
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TEMP TABLE rocksdb_alignment_status (\
             strategy_slug TEXT PRIMARY KEY,state TEXT NOT NULL,phase TEXT NOT NULL,\
             progress_percent INTEGER NOT NULL,updated_at TIMESTAMPTZ,completed_at TIMESTAMPTZ,\
             automatic_enabled BOOLEAN NOT NULL,automatic_updated_at TIMESTAMPTZ,message TEXT)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO rocksdb_alignment_status \
             (strategy_slug,state,phase,progress_percent,automatic_enabled,message) \
             VALUES ('binance_mm_alpha','mismatch','complete',100,TRUE,'one group differs')",
        )
        .execute(&pool)
        .await
        .unwrap();
        persist_alignment_failure(
            &pool,
            "binance_mm_alpha",
            &AlignmentFailure {
                reason: "aligned=false".into(),
                mismatch: true,
            },
        )
        .await
        .unwrap();
        let mismatch: (bool, String, String, bool) = sqlx::query_as(
            "SELECT automatic_enabled,state,message,automatic_updated_at IS NOT NULL \
             FROM rocksdb_alignment_status WHERE strategy_slug='binance_mm_alpha'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            mismatch,
            (false, "mismatch".into(), "one group differs".into(), true)
        );

        sqlx::query(
            "UPDATE rocksdb_alignment_status SET automatic_enabled=TRUE,state='running' \
             WHERE strategy_slug='binance_mm_alpha'",
        )
        .execute(&pool)
        .await
        .unwrap();
        persist_alignment_failure(
            &pool,
            "binance_mm_alpha",
            &AlignmentFailure {
                reason: "timed out".into(),
                mismatch: false,
            },
        )
        .await
        .unwrap();
        let failed: (bool, String, String) = sqlx::query_as(
            "SELECT automatic_enabled,state,message FROM rocksdb_alignment_status \
             WHERE strategy_slug='binance_mm_alpha'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(failed, (false, "failed".into(), "timed out".into()));
        assert!(
            !load_automatic_alignment_enabled(&pool, "binance_mm_alpha")
                .await
                .unwrap()
        );
        sqlx::query(
            "UPDATE rocksdb_alignment_status SET automatic_enabled=TRUE,\
             automatic_updated_at=CURRENT_TIMESTAMP WHERE strategy_slug='binance_mm_alpha'",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!(
            load_automatic_alignment_enabled(&pool, "binance_mm_alpha")
                .await
                .unwrap()
        );
    }

    #[test]
    fn enables_order_synthesis_for_center_backed_intra() {
        assert!(order_synthesis_enabled("binance-intra-arb01"));
        assert!(order_synthesis_enabled("bybit-intra-arb01"));
        assert!(order_synthesis_enabled("bybit-intra-arb02"));
    }

    #[test]
    fn futures_only_market_making_uses_symbols_already_stored_in_postgres() {
        assert!(!uses_online_symbols(&strategy(
            "binance_mm_alpha",
            "binance",
            "market_making"
        )));
        assert!(uses_online_symbols(&strategy(
            "binance_exec_trade01",
            "binance",
            "cta"
        )));
        assert!(uses_online_symbols(&strategy(
            "binance-intra-arb01",
            "binance",
            "intra_exchange"
        )));
        let mut rapidx = strategy("binance_cta_rx01", "binance", "cta");
        rapidx.account_mode = "rapidx".to_string();
        assert!(!uses_online_symbols(&rapidx));
        let mut rapidx_futures = strategy("binance_exec_trade05", "binance", "cta");
        rapidx_futures.account_mode = "rapidx".to_string();
        assert!(!uses_online_symbols(&rapidx_futures));
        assert_eq!(account_datasets(&rapidx_futures), ["funding", "interest"]);
    }

    #[test]
    fn parses_cta_manager_symbols_for_the_requested_source() {
        let payload = r#"{
            "generated_at_us": 1789526000457360,
            "sources": [
                {"source_id": "binance_exec_trade01", "symbols": [
                    {"symbol": "BTCUSDT", "venue_code": 1, "venue": "BinanceFutures",
                     "first_event_ts_us": 10, "first_fill_ts_us": 12, "last_fill_ts_us": 20},
                    {"symbol": "牛来USDT", "venue_code": 1, "venue": "BinanceFutures",
                     "first_event_ts_us": 30, "first_fill_ts_us": 31, "last_fill_ts_us": 40},
                    {"symbol": "ANCHORONLY", "venue_code": 1, "venue": null,
                     "first_event_ts_us": null, "first_fill_ts_us": null, "last_fill_ts_us": null}
                ]},
                {"source_id": "binance_exec_trade02", "symbols": [
                    {"symbol": "OTHERUSDT", "venue_code": 1, "venue": "BinanceFutures",
                     "first_event_ts_us": 1, "first_fill_ts_us": 2, "last_fill_ts_us": 3}
                ]}
            ]
        }"#;
        let response: CtaManagerSymbolsResponse = serde_json::from_str(payload).unwrap();
        let strategy = strategy("binance_exec_trade01", "binance", "cta");
        let entries: Vec<CtaManagerSymbol> = response
            .sources
            .into_iter()
            .filter(|source| source.source_id == strategy.slug)
            .flat_map(|source| source.symbols)
            .collect();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].symbol, "BTCUSDT");
        assert_eq!(entries[0].first_fill_ts_us, Some(12));
        assert_eq!(entries[1].symbol, "牛来USDT");
        assert_eq!(entries[2].first_fill_ts_us, None);
    }

    #[test]
    fn merges_cta_symbols_without_corrupting_unicode_names() {
        assert_eq!(
            merge_cta_symbols(
                ["BTCUSDT".to_string(), "牛来USDT".to_string()],
                ["ethusdt".to_string(), "BTCUSDT".to_string()],
            ),
            vec!["BTCUSDT", "ethusdt", "牛来USDT"]
        );
        // The online-list normalizer strips non-ASCII and would corrupt the
        // same input; CTA symbols must keep their canonical contract name.
        assert_eq!(normalize_online_symbol("牛来USDT"), Some("USDTUSDT".into()));
    }

    #[test]
    fn parses_and_normalizes_online_symbol_union() {
        let payload = serde_json::to_vec(&vec![
            Some(r#"["btc-usdt-swap","ETH_USDT@hedge"]"#),
            None,
            Some(r#"["BTCUSDT","SOL"]"#),
        ])
        .unwrap();
        assert_eq!(
            parse_redis_mget(&payload).unwrap(),
            vec!["BTCUSDT", "ETHUSDT", "SOLUSDT"]
        );
    }

    #[test]
    fn normalizes_mkt_signal_symbol_shapes() {
        assert_eq!(
            normalize_online_symbol("BTC-USDT-SWAP"),
            Some("BTCUSDT".to_string())
        );
        assert_eq!(
            normalize_online_symbol("1000PEPE_USDT@binance"),
            Some("1000PEPEUSDT".to_string())
        );
        assert_eq!(normalize_online_symbol(""), None);
    }

    #[test]
    fn keeps_recently_traded_symbols_after_they_leave_online_lists() {
        assert_eq!(
            merge_trade_symbols(
                ["BTCUSDT".to_string(), "ETHUSDT".to_string()],
                ["linkusdt".to_string(), "BTC-USDT-SWAP".to_string()],
            ),
            vec!["BTCUSDT", "ETHUSDT", "LINKUSDT"]
        );
    }
}
