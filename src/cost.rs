//! Cost accounting. Each completion appends one structured JSONL line
//! (§9.1). No PII is recorded (I5): only route, model, token counts, cost.

use crate::json::escape_string;
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::time::{SystemTime, UNIX_EPOCH};

/// One cost record. Local routes always cost 0.0 USD.
#[derive(Debug, Clone, PartialEq)]
pub struct CostRecord {
    pub ts_secs: u64,
    pub route: &'static str,
    pub model: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cost_usd: f64,
    pub logprob: Option<f64>,
}

impl CostRecord {
    /// Build a record, stamping the current time.
    pub fn new(
        route: &'static str,
        model: &str,
        prompt_tokens: u64,
        completion_tokens: u64,
        cost_usd: f64,
    ) -> Self {
        Self {
            ts_secs: now_secs(),
            route,
            model: model.to_string(),
            prompt_tokens,
            completion_tokens,
            cost_usd,
            logprob: None,
        }
    }

    /// Attach the local-answer mean log-probability (cascade confidence signal),
    /// used by `calibrate --logprob`. It is a single number, never content (I5).
    pub fn with_logprob(mut self, logprob: Option<f64>) -> Self {
        self.logprob = logprob;
        self
    }

    /// Serialize to a single JSONL line (no trailing newline).
    pub fn to_jsonl(&self) -> String {
        let lp = match self.logprob {
            Some(v) => format!(",\"logprob\":{}", format_logprob(v)),
            None => String::new(),
        };
        format!(
            "{{\"ts\":{},\"route\":\"{}\",\"model\":\"{}\",\"prompt_tokens\":{},\"completion_tokens\":{},\"cost_usd\":{}{}}}",
            self.ts_secs,
            escape_string(self.route),
            escape_string(&self.model),
            self.prompt_tokens,
            self.completion_tokens,
            format_cost(self.cost_usd),
            lp,
        )
    }

    /// Append this record to the given log file, creating it if needed.
    ///
    /// The line (including its trailing newline) is built first and written with a
    /// single `write_all`, not `writeln!` — `writeln!` issues a separate syscall for
    /// the content and the `\n`, which under the thread-per-connection server can
    /// interleave with another thread's append (O_APPEND makes each *write* atomic,
    /// but not a pair of them), concatenating two records on one line and corrupting
    /// the JSONL. One write keeps each record on its own line (ADR-162); mirrors
    /// `append_access_log`.
    pub fn append_to(&self, path: &str) -> std::io::Result<()> {
        let mut f = OpenOptions::new().create(true).append(true).open(path)?;
        f.write_all(format!("{}\n", self.to_jsonl()).as_bytes())
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A record read back from the JSONL log (route is owned, unlike `CostRecord`).
#[derive(Debug, Clone, PartialEq)]
pub struct LoggedRecord {
    /// Unix timestamp (seconds) parsed from the `ts` field (IMP-26: today filter).
    pub ts_secs: u64,
    pub route: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cost_usd: f64,
    pub logprob: Option<f64>,
}

/// Parse a single JSONL cost line; returns None for blank/malformed lines.
pub fn parse_log_line(line: &str) -> Option<LoggedRecord> {
    let v = crate::json::parse(line.trim()).ok()?;
    let route = v.get("route")?.as_str()?.to_string();
    Some(LoggedRecord {
        ts_secs: num(&v, "ts").map(|f| f as u64).unwrap_or(0),
        route,
        prompt_tokens: num(&v, "prompt_tokens").unwrap_or(0.0) as u64,
        completion_tokens: num(&v, "completion_tokens").unwrap_or(0.0) as u64,
        cost_usd: num(&v, "cost_usd").unwrap_or(0.0),
        logprob: num(&v, "logprob"),
    })
}

/// Unix timestamp (seconds) for the start of today (00:00:00 UTC).
pub fn today_start_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 86400 * 86400)
        .unwrap_or(0)
}

/// Count and sum prompt+completion tokens for cloud records logged today
/// (UTC day). Returns `(count, tokens)`. Used by IMP-26 to initialise the
/// budget counter and by the route preview's budget/spike derivation.
///
/// The file is streamed line by line rather than materialised. To preserve the
/// callers' long-standing best-effort contract, a missing or unreadable/corrupt
/// log yields `(0, 0)` — the same values those callers already used when
/// `read_log` failed.
pub fn today_cloud_usage(path: &str) -> (u64, u64) {
    let today = today_start_secs();
    fold_log(path, (0, 0), |acc, r| {
        if r.ts_secs >= today && r.route == "cloud" {
            acc.0 += 1;
            acc.1 += r.prompt_tokens + r.completion_tokens;
        }
    })
    .unwrap_or((0, 0))
}

/// Sum of cloud prompt+completion tokens logged today (UTC day).
/// Used by IMP-26 to initialise the budget counter from an existing cost log.
pub fn today_cloud_tokens(path: &str) -> u64 {
    today_cloud_usage(path).1
}

/// One UTC day's rolled-up counters (IMP-48). Same route buckets and token
/// fields as `CostSummary`, but grouped by day so a dashboard can draw a trend.
/// `local_*_tokens` are kept separately to price the day's savings (IMP-37); the
/// price lives in the proxy, so this struct stays price-agnostic.
#[derive(Debug, Clone, PartialEq)]
pub struct DailySummary {
    /// UTC midnight (Unix seconds) of the day this row covers.
    pub day_start_secs: u64,
    pub local: u64,
    pub cloud: u64,
    pub cache: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cloud_cost_usd: f64,
    pub local_prompt_tokens: u64,
    pub local_completion_tokens: u64,
}

/// Group cost-log records into per-UTC-day summaries (IMP-48), returning at most
/// the `max_days` most recent days that have data, ascending by day (`0` = no
/// truncation). Reuses the cost log as the single source of truth — no separate
/// history file to keep in sync, and it inherits the log's PII-free guarantee
/// (I3). Route buckets mirror `fold_record`: exact + semantic cache both count
/// as `cache`. Non-finite costs from a corrupt line are skipped so one bad
/// record cannot poison a day's total.
pub fn daily_summaries(records: &[LoggedRecord], max_days: usize) -> Vec<DailySummary> {
    let mut by_day: BTreeMap<u64, DailySummary> = BTreeMap::new();
    for r in records {
        fold_daily_record(&mut by_day, r);
    }
    finish_daily_summaries(by_day, max_days)
}

fn fold_daily_record(by_day: &mut BTreeMap<u64, DailySummary>, r: &LoggedRecord) {
    let day = r.ts_secs / 86400 * 86400;
    let d = by_day.entry(day).or_insert_with(|| DailySummary {
        day_start_secs: day,
        local: 0,
        cloud: 0,
        cache: 0,
        prompt_tokens: 0,
        completion_tokens: 0,
        cloud_cost_usd: 0.0,
        local_prompt_tokens: 0,
        local_completion_tokens: 0,
    });
    match r.route.as_str() {
        "local" => {
            d.local += 1;
            d.local_prompt_tokens += r.prompt_tokens;
            d.local_completion_tokens += r.completion_tokens;
        }
        "cloud" => d.cloud += 1,
        "cache" | "semantic_cache" => d.cache += 1,
        _ => {}
    }
    d.prompt_tokens += r.prompt_tokens;
    d.completion_tokens += r.completion_tokens;
    if r.cost_usd.is_finite() {
        d.cloud_cost_usd += r.cost_usd;
    }
}

fn finish_daily_summaries(
    by_day: BTreeMap<u64, DailySummary>,
    max_days: usize,
) -> Vec<DailySummary> {
    // BTreeMap already yields ascending order; keep the most recent `max_days`.
    let mut days: Vec<DailySummary> = by_day.into_values().collect();
    if max_days > 0 && days.len() > max_days {
        days.drain(0..days.len() - max_days);
    }
    days
}

fn num(v: &crate::json::JsonValue, key: &str) -> Option<f64> {
    match v.get(key) {
        Some(crate::json::JsonValue::Number(f)) => Some(*f),
        _ => None,
    }
}

/// Lazy iterator over the parseable records in a cost log.
///
/// Malformed lines are silently dropped, matching the long-standing log-read
/// contract. A line that cannot be read as UTF-8, or any other I/O failure,
/// is yielded once as `Err` and ends the iterator. No record-count or byte
/// limit is imposed, preserving the all-time aggregation contract.
pub struct LogRecordReader {
    lines: Option<std::io::Lines<BufReader<std::fs::File>>>,
    failed: bool,
}

impl Iterator for LogRecordReader {
    type Item = std::io::Result<LoggedRecord>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        let lines = self.lines.as_mut()?;
        loop {
            match lines.next() {
                Some(Ok(line)) => {
                    if let Some(record) = parse_log_line(&line) {
                        return Some(Ok(record));
                    }
                }
                Some(Err(e)) => {
                    self.failed = true;
                    return Some(Err(e));
                }
                None => return None,
            }
        }
    }
}

/// Open a cost log for lazy, line-by-line record iteration (missing file ->
/// empty iterator).
///
/// Opening the file is eager, but reading and parsing are lazy: peak memory is
/// one line plus the caller's own aggregation state, not the number of records.
/// `NotFound` yields an empty iterator; other open errors are returned eagerly;
/// read/UTF-8 errors are returned by the iterator. Callers that `collect` the
/// iterator intentionally reintroduce memory proportional to the record count,
/// so aggregate consumers should fold records as they arrive instead.
pub fn read_log(path: &str) -> std::io::Result<LogRecordReader> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LogRecordReader {
                lines: None,
                failed: false,
            })
        }
        Err(e) => return Err(e),
    };
    Ok(LogRecordReader {
        lines: Some(BufReader::new(file).lines()),
        failed: false,
    })
}

/// Stream a cost log line by line, folding each parseable record into `init`.
///
/// This is the shared implementation behind the aggregate-only readers. Its
/// error semantics deliberately match `read_log`: `NotFound` yields the initial
/// accumulator, invalid UTF-8 in any line and any other I/O error propagate as
/// `Err`, and lines that do not parse are silently dropped. No record-count or
/// byte limit is imposed, preserving the all-time aggregation contract.
fn fold_log<T>(
    path: &str,
    init: T,
    mut fold: impl FnMut(&mut T, LoggedRecord),
) -> std::io::Result<T> {
    let mut acc = init;
    for record in read_log(path)? {
        fold(&mut acc, record?);
    }
    Ok(acc)
}

/// Aggregate a cost log directly into per-UTC-day summaries, without
/// materialising every record. The result is identical to collecting the
/// records yielded by `read_log(path)?` and applying `daily_summaries`, including
/// missing-file, invalid-UTF-8, broken-line, ordering, and truncation behaviour;
/// only the peak-memory shape differs.
pub fn daily_summaries_log(path: &str, max_days: usize) -> std::io::Result<Vec<DailySummary>> {
    let by_day: BTreeMap<u64, DailySummary> = fold_log(path, BTreeMap::new(), |by_day, r| {
        fold_daily_record(by_day, &r);
    })?;
    Ok(finish_daily_summaries(by_day, max_days))
}

/// Aggregate a cost log directly from its lines, without materialising every
/// record. The result is identical to collecting the records yielded by
/// `read_log(path)?` and applying `summarize`; only the peak-memory shape differs.
pub fn summarize_log(path: &str) -> std::io::Result<CostSummary> {
    fold_log(path, empty_summary(), |s, r| fold_record(s, &r))
}

/// Variant of `summarize_log` used by the human-readable stats path, which
/// also reports logprob percentiles. Percentiles inherently require the finite
/// logprob values, so those values are retained while the much larger record
/// structs are still folded away line by line.
pub(crate) fn summarize_log_with_logprobs(
    path: &str,
) -> std::io::Result<(CostSummary, Option<LogprobStats>)> {
    let (summary, values) = fold_log(path, (empty_summary(), Vec::new()), |(s, values), r| {
        fold_record(s, &r);
        if let Some(v) = r.logprob.filter(|v| v.is_finite()) {
            values.push(v);
        }
    })?;
    Ok((summary, logprob_stats_from_values(values)))
}

/// Read only the two columns calibration consumes — every record's prompt-token
/// count and every present logprob value — without materialising every record.
/// The result is identical to deriving those columns from the collected records
/// yielded by `read_log(path)?` for every input; only the peak-memory shape
/// differs. Logprob values are collected exactly as present (`Some` values are
/// not filtered), matching calibration's long-standing input semantics.
pub fn calibrate_columns_log(path: &str) -> std::io::Result<(Vec<u64>, Vec<f64>)> {
    fold_log(path, (Vec::new(), Vec::new()), |(tokens, logprobs), r| {
        tokens.push(r.prompt_tokens);
        if let Some(v) = r.logprob {
            logprobs.push(v);
        }
    })
}

/// Aggregate view of a cost log.
#[derive(Debug, Clone, PartialEq)]
pub struct CostSummary {
    pub total: u64,
    pub local: u64,
    pub cloud: u64,
    pub cache: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cloud_cost_usd: f64,
    /// Prompt/completion tokens attributable to **local** routes only (IMP-37).
    /// Kept separate from the global token totals so the proxy can price them at
    /// the configured cloud rate to estimate "what these requests would have
    /// cost on the cloud backend" — the savings from routing local. Cache hits
    /// are excluded: their counterfactual (would it have been local or cloud?)
    /// is ambiguous, so only unambiguously-local work is counted. Price-agnostic
    /// here; the proxy owns the price and does the multiplication (ADR-166).
    pub local_prompt_tokens: u64,
    pub local_completion_tokens: u64,
}

impl CostSummary {
    pub fn cloud_rate(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            self.cloud as f64 / self.total as f64
        }
    }

    pub fn cache_rate(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            self.cache as f64 / self.total as f64
        }
    }

    /// Counterfactual hosted-gateway fees on this summary's cloud spend
    /// (see `gateway_fee_estimate`). Zero when nothing was spent on cloud.
    pub fn gateway_fees(&self) -> GatewayFeeEstimate {
        gateway_fee_estimate(self.cloud_cost_usd)
    }

    /// Machine-readable summary for `pasture stats --json` (CI / dashboards).
    /// `cloud_cost_usd` is guaranteed finite by `summarize`.
    pub fn to_json(&self) -> String {
        let cost = if self.cloud_cost_usd.is_finite() {
            self.cloud_cost_usd
        } else {
            0.0
        };
        let fees = self.gateway_fees();
        format!(
            "{{\"total\":{},\"local\":{},\"cloud\":{},\"cache\":{},\"cloud_rate\":{:.6},\"cache_rate\":{:.6},\"prompt_tokens\":{},\"completion_tokens\":{},\"cloud_cost_usd\":{:.6},\"gateway_fee_avoided_openrouter_usd\":{:.6},\"gateway_fee_avoided_cloudflare_usd\":{:.6}}}",
            self.total,
            self.local,
            self.cloud,
            self.cache,
            self.cloud_rate(),
            self.cache_rate(),
            self.prompt_tokens,
            self.completion_tokens,
            cost,
            fees.openrouter_usd,
            fees.cloudflare_usd
        )
    }
}

/// Published credit-purchase fee for OpenRouter (card payments): 5.5% of the
/// purchase amount, with a minimum fee of $0.80 per purchase. Inference itself
/// is passed through at provider list price — the fee is charged on buying
/// credit. Source: OpenRouter pricing page (FAQ), measured 2026-11-18. If the
/// published rate changes, update these constants (and the as-of note in the
/// display strings) — nothing else derives from them.
pub const OPENROUTER_CREDIT_FEE_RATE: f64 = 0.055;
pub const OPENROUTER_CREDIT_FEE_MIN_USD: f64 = 0.80;

/// Published credit-purchase fee for Cloudflare AI Gateway Unified Billing:
/// 5% of the credit purchase; inference passes through at list price.
/// Source: Cloudflare AI Gateway pricing documentation, measured 2026-11-18.
pub const CLOUDFLARE_UNIFIED_BILLING_FEE_RATE: f64 = 0.05;

/// Counterfactual estimate of the intermediation fees a hosted gateway would
/// have charged on a given amount of cloud spend. Pasture pays providers
/// directly with the user's own key (BYOK), so this fee is structurally $0 —
/// the estimate exists to put a number on that difference. It is a projection
/// from published rates, not a measurement of any actual gateway bill.
#[derive(Debug, Clone, PartialEq)]
pub struct GatewayFeeEstimate {
    pub openrouter_usd: f64,
    pub cloudflare_usd: f64,
}

/// Estimate the hosted-gateway fees on `cloud_cost_usd` of provider spend.
///
/// Model: routing the same spend through a hosted gateway means buying that
/// much credit there first, so the fee applies to the spend amount.
/// OpenRouter's per-purchase minimum is applied once to the aggregate, so
/// spend split into many small purchases would really incur more — this is a
/// lower bound. Zero or non-finite spend estimates as zero fees (a corrupt
/// log line must not poison the display).
pub fn gateway_fee_estimate(cloud_cost_usd: f64) -> GatewayFeeEstimate {
    if !cloud_cost_usd.is_finite() || cloud_cost_usd <= 0.0 {
        return GatewayFeeEstimate {
            openrouter_usd: 0.0,
            cloudflare_usd: 0.0,
        };
    }
    GatewayFeeEstimate {
        openrouter_usd: (cloud_cost_usd * OPENROUTER_CREDIT_FEE_RATE)
            .max(OPENROUTER_CREDIT_FEE_MIN_USD),
        cloudflare_usd: cloud_cost_usd * CLOUDFLARE_UNIFIED_BILLING_FEE_RATE,
    }
}

/// Summarise parsed records by route, tokens, and spend.
/// Distribution of the cascade confidence signal (local mean log-probability).
#[derive(Debug, Clone, PartialEq)]
pub struct LogprobStats {
    pub count: usize,
    pub mean: f64,
    pub min: f64,
    pub p10: f64,
    pub median: f64,
}

/// Summarize the logged local mean log-probabilities, if any are present.
/// Lower values mean the local model was less confident; the low percentiles
/// are what `calibrate --logprob` uses to pick an escalation threshold.
pub fn logprob_summary(records: &[LoggedRecord]) -> Option<LogprobStats> {
    // Skip non-finite values: a corrupt log line (e.g. "logprob":1e400 parses to
    // inf) must not poison the mean/percentiles used by `calibrate --logprob`.
    let lps: Vec<f64> = records
        .iter()
        .filter_map(|r| r.logprob)
        .filter(|v| v.is_finite())
        .collect();
    logprob_stats_from_values(lps)
}

fn logprob_stats_from_values(mut lps: Vec<f64>) -> Option<LogprobStats> {
    if lps.is_empty() {
        return None;
    }
    lps.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = lps.len();
    // n >= 1 guaranteed by the is_empty() guard above; n.saturating_sub(1)
    // makes the invariant self-documenting and safe if the guard is ever moved.
    let quantile = |q: f64| lps[((q * n as f64).floor() as usize).min(n.saturating_sub(1))];
    Some(LogprobStats {
        count: n,
        mean: lps.iter().sum::<f64>() / n as f64,
        min: lps[0],
        p10: quantile(0.10),
        median: quantile(0.50),
    })
}

/// Fold one record into a running summary (route counts, tokens, spend). Shared
/// by `summarize` (whole-slice) and the proxy's incremental metrics cache (IMP-32,
/// ADR-151) so both produce identical aggregates.
pub fn fold_record(s: &mut CostSummary, r: &LoggedRecord) {
    s.total += 1;
    match r.route.as_str() {
        "local" => {
            s.local += 1;
            // Accumulate local-route tokens for the savings estimate (IMP-37).
            s.local_prompt_tokens += r.prompt_tokens;
            s.local_completion_tokens += r.completion_tokens;
        }
        "cloud" => s.cloud += 1,
        // Both the exact-match ("cache") and semantic ("semantic_cache", ADR-150)
        // caches serve a request without a backend call at zero cost, so both count
        // toward the `cache` bucket (ADR-195). Otherwise a semantic-cache hit would
        // inflate `total` without landing in any bucket, breaking the invariant
        // total = local + cloud + cache and undercounting `cache_rate`.
        "cache" | "semantic_cache" => s.cache += 1,
        _ => {}
    }
    s.prompt_tokens += r.prompt_tokens;
    s.completion_tokens += r.completion_tokens;
    // Ignore non-finite costs (corrupt log line) so one bad record cannot
    // turn the whole spend total into NaN/inf.
    if r.cost_usd.is_finite() {
        s.cloud_cost_usd += r.cost_usd;
    }
}

fn empty_summary() -> CostSummary {
    CostSummary {
        total: 0,
        local: 0,
        cloud: 0,
        cache: 0,
        prompt_tokens: 0,
        completion_tokens: 0,
        cloud_cost_usd: 0.0,
        local_prompt_tokens: 0,
        local_completion_tokens: 0,
    }
}

pub fn summarize(records: &[LoggedRecord]) -> CostSummary {
    let mut s = empty_summary();
    for r in records {
        fold_record(&mut s, r);
    }
    s
}

/// Format an f64 as a valid JSON number with up to `decimals` places,
/// trimming trailing zeros. Non-finite values (inf/NaN) serialise as `0` —
/// they are invalid JSON numbers and would corrupt the log file. A negative
/// zero that trims to a bare `-` also collapses to `0`.
fn format_number(v: f64, decimals: usize) -> String {
    if !v.is_finite() {
        return "0".to_string();
    }
    let s = format!("{v:.decimals$}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-" {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Format a USD cost with up to 6 decimal places.
fn format_cost(cost: f64) -> String {
    format_number(cost, 6)
}

/// Format a (typically negative) mean log-probability with up to 4 decimals.
fn format_logprob(v: f64) -> String {
    format_number(v, 4)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_log_vec(path: &str) -> Vec<LoggedRecord> {
        read_log(path)
            .unwrap()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap()
    }

    #[test]
    fn test_to_jsonl_local_zero_cost() {
        let r = CostRecord {
            ts_secs: 100,
            route: "local",
            model: "llama3".to_string(),
            prompt_tokens: 10,
            completion_tokens: 5,
            cost_usd: 0.0,
            logprob: None,
        };
        let line = r.to_jsonl();
        assert!(line.contains("\"route\":\"local\""));
        assert!(line.contains("\"cost_usd\":0"));
        assert!(line.contains("\"prompt_tokens\":10"));
    }

    #[test]
    fn test_to_jsonl_cloud_cost_formatted() {
        let r = CostRecord {
            ts_secs: 1,
            route: "cloud",
            model: "gpt".to_string(),
            prompt_tokens: 1000,
            completion_tokens: 200,
            cost_usd: 0.0125,
            logprob: None,
        };
        assert!(r.to_jsonl().contains("\"cost_usd\":0.0125"));
    }

    #[test]
    fn test_concurrent_appends_keep_one_record_per_line() {
        // ADR-162: append_to must write each record as exactly one line even under
        // concurrent appends from many threads (the thread-per-connection server).
        // writeln! issued the content and the '\n' as two syscalls, which could
        // interleave and concatenate two records on one line; read_log's malformed-line
        // skip would then silently drop both. A single write_all keeps each record intact.
        let path = format!(
            "{}/pasture_cost_concurrent_{}_{}.jsonl",
            std::env::temp_dir().display(),
            std::process::id(),
            now_secs(),
        );
        let _ = std::fs::remove_file(&path);
        const THREADS: usize = 8;
        const PER_THREAD: usize = 64;
        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                let p = path.clone();
                std::thread::spawn(move || {
                    for _ in 0..PER_THREAD {
                        CostRecord::new("cloud", "m", 1, 1, 0.001)
                            .append_to(&p)
                            .unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let total = THREADS * PER_THREAD;
        // Every physical line must parse (no concatenated/torn records) and the
        // count must equal the number of appends (none lost to corruption).
        let content = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), total, "every append must be its own line");
        for line in &lines {
            assert!(
                parse_log_line(line).is_some(),
                "every line must be a parseable record: {line:?}"
            );
        }
        assert_eq!(read_log_vec(&path).len(), total, "no record lost");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_read_log_missing_file_iterates_empty() {
        let path = format!(
            "{}/pasture_cost_missing_iterator_{}_{}.jsonl",
            std::env::temp_dir().display(),
            std::process::id(),
            now_secs(),
        );
        let _ = std::fs::remove_file(&path);
        let mut records = read_log(&path).unwrap();
        assert!(records.next().is_none());
    }

    #[test]
    fn test_read_log_rejects_invalid_utf8() {
        // read_log streams lines via BufReader. Fully consuming the iterator
        // preserves the old read_to_string contract: any non-UTF-8 byte fails
        // the read rather than silently truncating or lossy-decoding.
        let path = format!(
            "{}/pasture_cost_utf8_{}_{}.jsonl",
            std::env::temp_dir().display(),
            std::process::id(),
            now_secs(),
        );
        let _ = std::fs::remove_file(&path);
        let mut bytes = CostRecord::new("local", "m", 1, 1, 0.0)
            .to_jsonl()
            .into_bytes();
        bytes.push(b'\n');
        bytes.extend_from_slice(&[0xff, 0xfe]);
        std::fs::write(&path, bytes).unwrap();
        let mut records = read_log(&path).unwrap();
        assert!(records.next().unwrap().is_ok(), "first line is valid");
        assert!(
            records.next().unwrap().is_err(),
            "invalid UTF-8 must surface as an iterator error"
        );
        assert!(records.next().is_none(), "an I/O error ends iteration");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_read_log_skips_broken_lines_keeps_order() {
        // Valid records interleaved with unparseable lines: only the valid
        // records come back, in file order.
        let path = format!(
            "{}/pasture_cost_broken_{}_{}.jsonl",
            std::env::temp_dir().display(),
            std::process::id(),
            now_secs(),
        );
        let _ = std::fs::remove_file(&path);
        let a = CostRecord::new("local", "m", 1, 2, 0.0);
        let b = CostRecord::new("cloud", "m", 3, 4, 0.5);
        let content = format!(
            "{}\nnot json\n{}\n{{\"route\":123}}\n\n",
            a.to_jsonl(),
            b.to_jsonl()
        );
        std::fs::write(&path, content).unwrap();
        let records = read_log_vec(&path);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].route, "local");
        assert_eq!(records[0].prompt_tokens, 1);
        assert_eq!(records[1].route, "cloud");
        assert_eq!(records[1].cost_usd, 0.5);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_summarize_log_matches_summarize_read_log() {
        // ADR-297: streaming aggregation must be byte-for-byte equivalent in
        // meaning to the materializing read path, including broken-line drops.
        let path = format!(
            "{}/pasture_cost_summarize_stream_{}_{}.jsonl",
            std::env::temp_dir().display(),
            std::process::id(),
            now_secs(),
        );
        let _ = std::fs::remove_file(&path);
        let a = CostRecord::new("local", "m", 10, 5, 0.0);
        let b = CostRecord::new("cloud", "m", 20, 8, 0.01);
        let c = CostRecord::new("semantic_cache", "m", 3, 2, 0.0);
        std::fs::write(
            &path,
            format!(
                "{}\nnot json\n{}\n{}\n",
                a.to_jsonl(),
                b.to_jsonl(),
                c.to_jsonl()
            ),
        )
        .unwrap();
        let expected = summarize(&read_log_vec(&path));
        let streamed = summarize_log(&path).unwrap();
        assert_eq!(streamed, expected);
        assert_eq!(
            (
                streamed.total,
                streamed.local,
                streamed.cloud,
                streamed.cache
            ),
            (3, 1, 1, 1)
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_summarize_log_rejects_invalid_utf8() {
        // The streaming aggregate preserves read_log's error semantics: any
        // non-UTF-8 line is an I/O error, not a silently skipped bad record.
        let path = format!(
            "{}/pasture_cost_summarize_utf8_{}_{}.jsonl",
            std::env::temp_dir().display(),
            std::process::id(),
            now_secs(),
        );
        let _ = std::fs::remove_file(&path);
        let mut bytes = CostRecord::new("local", "m", 1, 1, 0.0)
            .to_jsonl()
            .into_bytes();
        bytes.push(b'\n');
        bytes.extend_from_slice(&[0xff, 0xfe]);
        std::fs::write(&path, bytes).unwrap();
        assert!(summarize_log(&path).is_err());
        assert!(summarize_log_with_logprobs(&path).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_daily_summaries_log_matches_materialized_path_with_broken_lines() {
        // ADR-298: per-day streaming aggregation must match the materializing
        // read path exactly, including broken-line drops and max_days truncation.
        const DAY: u64 = 86_400;
        let path = format!(
            "{}/pasture_cost_daily_stream_{}_{}.jsonl",
            std::env::temp_dir().display(),
            std::process::id(),
            now_secs(),
        );
        let _ = std::fs::remove_file(&path);
        let rec = |ts_secs: u64,
                   route: &'static str,
                   prompt_tokens: u64,
                   completion_tokens: u64,
                   cost_usd: f64| CostRecord {
            ts_secs,
            route,
            model: "m".to_string(),
            prompt_tokens,
            completion_tokens,
            cost_usd,
            logprob: None,
        };
        std::fs::write(
            &path,
            format!(
                "{}\nnot json\n{}\n{{\"route\":123}}\n{}\n\n{}\n",
                rec(DAY * 103, "local", 7, 3, 0.0).to_jsonl(),
                rec(DAY * 100, "local", 100, 50, 0.0).to_jsonl(),
                rec(DAY * 101, "cloud", 20, 10, 0.02).to_jsonl(),
                rec(DAY * 102, "semantic_cache", 5, 5, 0.0).to_jsonl(),
            ),
        )
        .unwrap();
        let records = read_log_vec(&path);
        for max_days in [0, 2, 30] {
            assert_eq!(
                daily_summaries_log(&path, max_days).unwrap(),
                daily_summaries(&records, max_days),
                "max_days={max_days}"
            );
        }
        let truncated = daily_summaries_log(&path, 2).unwrap();
        assert_eq!(truncated.len(), 2);
        assert_eq!(truncated[0].day_start_secs, DAY * 102);
        assert_eq!(truncated[1].day_start_secs, DAY * 103);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_daily_summaries_log_missing_file_is_empty() {
        let path = format!(
            "{}/pasture_cost_daily_missing_{}_{}.jsonl",
            std::env::temp_dir().display(),
            std::process::id(),
            now_secs(),
        );
        let _ = std::fs::remove_file(&path);
        assert!(daily_summaries_log(&path, 30).unwrap().is_empty());
    }

    #[test]
    fn test_daily_summaries_log_rejects_invalid_utf8() {
        let path = format!(
            "{}/pasture_cost_daily_utf8_{}_{}.jsonl",
            std::env::temp_dir().display(),
            std::process::id(),
            now_secs(),
        );
        let _ = std::fs::remove_file(&path);
        let mut bytes = CostRecord::new("local", "m", 1, 1, 0.0)
            .to_jsonl()
            .into_bytes();
        bytes.push(b'\n');
        bytes.extend_from_slice(&[0xff, 0xfe]);
        std::fs::write(&path, bytes).unwrap();
        assert!(daily_summaries_log(&path, 30).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_today_cloud_usage_counts_only_today_cloud_records() {
        // The route-preview budget derivation needs today's cloud count and
        // token sum only: yesterday's cloud records and today's non-cloud
        // records must not contribute.
        let path = format!(
            "{}/pasture_cost_today_usage_{}_{}.jsonl",
            std::env::temp_dir().display(),
            std::process::id(),
            now_secs(),
        );
        let _ = std::fs::remove_file(&path);
        let today = today_start_secs();
        let rec = |ts_secs: u64, route: &'static str, prompt: u64, completion: u64| CostRecord {
            ts_secs,
            route,
            model: "m".to_string(),
            prompt_tokens: prompt,
            completion_tokens: completion,
            cost_usd: 0.0,
            logprob: None,
        };
        let rows = [
            rec(today.saturating_sub(1), "cloud", 100, 10),
            rec(today, "cloud", 20, 3),
            rec(today + 1, "cloud", 30, 4),
            rec(today + 2, "local", 1000, 1000),
            rec(today + 3, "semantic_cache", 1000, 1000),
        ];
        std::fs::write(
            &path,
            rows.iter()
                .map(|r| r.to_jsonl())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();
        assert_eq!(today_cloud_usage(&path), (2, 20 + 3 + 30 + 4));
        assert_eq!(today_cloud_tokens(&path), 20 + 3 + 30 + 4);
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            today_cloud_usage(&path),
            (0, 0),
            "missing log is zero usage"
        );
    }

    #[test]
    fn test_summarize_log_with_logprobs_matches_materialized_path() {
        // Human-readable stats still needs exact logprob percentiles. Folding
        // rows while retaining only finite logprob values must give the same
        // summary and distribution as the old materialized-records path.
        let path = format!(
            "{}/pasture_cost_stream_logprob_{}_{}.jsonl",
            std::env::temp_dir().display(),
            std::process::id(),
            now_secs(),
        );
        let _ = std::fs::remove_file(&path);
        let rows = [
            CostRecord::new("local", "m", 10, 5, 0.0).with_logprob(Some(-0.2)),
            CostRecord::new("local", "m", 11, 6, 0.0).with_logprob(Some(-0.4)),
            CostRecord::new("cloud", "m", 20, 8, 0.01),
        ];
        std::fs::write(
            &path,
            rows.iter()
                .map(|r| r.to_jsonl())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();
        let records = read_log_vec(&path);
        let (summary, stats) = summarize_log_with_logprobs(&path).unwrap();
        assert_eq!(summary, summarize(&records));
        assert_eq!(stats, logprob_summary(&records));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_calibrate_columns_log_matches_read_log_columns() {
        // Calibration consumes only the prompt-token and logprob columns. The
        // streaming reader must return exactly the columns the materializing
        // path derives, including broken-line drops and records with no logprob.
        let path = format!(
            "{}/pasture_cost_calibrate_columns_{}_{}.jsonl",
            std::env::temp_dir().display(),
            std::process::id(),
            now_secs(),
        );
        let _ = std::fs::remove_file(&path);
        let rows = [
            CostRecord::new("local", "m", 10, 5, 0.0).with_logprob(Some(-0.2)),
            CostRecord::new("cloud", "m", 20, 8, 0.01),
            CostRecord::new("local", "m", 30, 6, 0.0).with_logprob(Some(-0.4)),
        ];
        std::fs::write(
            &path,
            format!(
                "{}\nnot json\n{}\n{{\"route\":123}}\n{}\n\n",
                rows[0].to_jsonl(),
                rows[1].to_jsonl(),
                rows[2].to_jsonl(),
            ),
        )
        .unwrap();
        let records = read_log_vec(&path);
        let expected = (
            records.iter().map(|r| r.prompt_tokens).collect::<Vec<_>>(),
            records.iter().filter_map(|r| r.logprob).collect::<Vec<_>>(),
        );
        assert_eq!(calibrate_columns_log(&path).unwrap(), expected);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_calibrate_columns_log_missing_file_is_empty() {
        let path = format!(
            "{}/pasture_cost_calibrate_columns_missing_{}_{}.jsonl",
            std::env::temp_dir().display(),
            std::process::id(),
            now_secs(),
        );
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            calibrate_columns_log(&path).unwrap(),
            (Vec::new(), Vec::new())
        );
    }

    #[test]
    fn test_format_cost_trims_zeros() {
        assert_eq!(format_cost(0.0), "0");
        assert_eq!(format_cost(1.5), "1.5");
        assert_eq!(format_cost(0.010000), "0.01");
    }

    #[test]
    fn test_to_jsonl_is_valid_json() {
        let r = CostRecord::new("cloud", "m\"odel", 1, 1, 0.001);
        let parsed = crate::json::parse(&r.to_jsonl());
        assert!(parsed.is_ok(), "JSONL line should parse: {}", r.to_jsonl());
    }

    #[test]
    fn test_append_to_writes_line() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("pasture-cost-test-{}.jsonl", now_secs()));
        let p = path.to_str().unwrap();
        let r = CostRecord::new("local", "llama3", 3, 2, 0.0);
        r.append_to(p).unwrap();
        let content = std::fs::read_to_string(p).unwrap();
        assert!(content.trim().ends_with('}'));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn test_parse_log_line_roundtrip() {
        let line = CostRecord::new("cloud", "gpt", 10, 4, 0.002).to_jsonl();
        let parsed = parse_log_line(&line).unwrap();
        assert_eq!(parsed.route, "cloud");
        assert_eq!(parsed.prompt_tokens, 10);
        assert_eq!(parsed.completion_tokens, 4);
        assert!((parsed.cost_usd - 0.002).abs() < 1e-9);
    }

    #[test]
    fn test_parse_log_line_rejects_garbage() {
        assert!(parse_log_line("not json").is_none());
        assert!(parse_log_line("").is_none());
    }

    #[test]
    fn test_summarize_counts_and_rates() {
        let recs = vec![
            LoggedRecord {
                ts_secs: 0,
                route: "local".into(),
                prompt_tokens: 10,
                completion_tokens: 5,
                cost_usd: 0.0,
                logprob: None,
            },
            LoggedRecord {
                ts_secs: 0,
                route: "cloud".into(),
                prompt_tokens: 20,
                completion_tokens: 8,
                cost_usd: 0.01,
                logprob: None,
            },
            LoggedRecord {
                ts_secs: 0,
                route: "cache".into(),
                prompt_tokens: 0,
                completion_tokens: 0,
                cost_usd: 0.0,
                logprob: None,
            },
            LoggedRecord {
                ts_secs: 0,
                route: "cloud".into(),
                prompt_tokens: 30,
                completion_tokens: 2,
                cost_usd: 0.02,
                logprob: None,
            },
        ];
        let s = summarize(&recs);
        assert_eq!((s.total, s.local, s.cloud, s.cache), (4, 1, 2, 1));
        assert_eq!(s.prompt_tokens, 60);
        assert_eq!(s.completion_tokens, 15);
        assert!((s.cloud_cost_usd - 0.03).abs() < 1e-9);
        assert!((s.cloud_rate() - 0.5).abs() < 1e-9);
        assert!((s.cache_rate() - 0.25).abs() < 1e-9);
    }

    #[test]
    fn test_summarize_empty() {
        let s = summarize(&[]);
        assert_eq!(s.total, 0);
        assert_eq!(s.cloud_rate(), 0.0);
    }

    #[test]
    fn test_summarize_counts_semantic_cache_as_cache() {
        // ADR-195: a "semantic_cache" route record must count toward the `cache`
        // bucket, not vanish into `total` only. Otherwise total != local+cloud+cache
        // and cache_rate undercounts. One exact + one semantic hit + one cloud.
        let mk = |route: &str| LoggedRecord {
            ts_secs: 0,
            route: route.into(),
            prompt_tokens: 0,
            completion_tokens: 0,
            cost_usd: 0.0,
            logprob: None,
        };
        let recs = vec![mk("cache"), mk("semantic_cache"), mk("cloud"), mk("local")];
        let s = summarize(&recs);
        assert_eq!(s.total, 4);
        assert_eq!(s.cache, 2, "exact + semantic hits both count as cache");
        // Invariant: every record lands in exactly one bucket.
        assert_eq!(
            s.local + s.cloud + s.cache,
            s.total,
            "total must equal local + cloud + cache"
        );
        assert!((s.cache_rate() - 0.5).abs() < 1e-9, "2/4 cache hits");
    }

    #[test]
    fn test_logprob_summary() {
        let mk = |lp: Option<f64>| LoggedRecord {
            ts_secs: 0,
            route: "local".into(),
            prompt_tokens: 1,
            completion_tokens: 1,
            cost_usd: 0.0,
            logprob: lp,
        };
        assert!(logprob_summary(&[mk(None), mk(None)]).is_none());
        let recs: Vec<LoggedRecord> = (1..=10).map(|i| mk(Some(-(i as f64) / 10.0))).collect();
        let st = logprob_summary(&recs).unwrap();
        assert_eq!(st.count, 10);
        assert!((st.mean - (-0.55)).abs() < 1e-9, "{}", st.mean);
        assert!((st.min - (-1.0)).abs() < 1e-9);
        assert!(st.p10 <= st.median);
    }

    #[test]
    fn test_summary_to_json_roundtrips() {
        let recs = vec![
            LoggedRecord {
                ts_secs: 0,
                route: "cloud".into(),
                prompt_tokens: 100,
                completion_tokens: 50,
                cost_usd: 0.0125,
                logprob: None,
            },
            LoggedRecord {
                ts_secs: 0,
                route: "local".into(),
                prompt_tokens: 10,
                completion_tokens: 5,
                cost_usd: 0.0,
                logprob: None,
            },
        ];
        let json = summarize(&recs).to_json();
        let v = crate::json::parse(&json).expect("stats --json must be valid JSON");
        assert_eq!(v.get("total").and_then(|x| x.as_f64()), Some(2.0));
        assert_eq!(v.get("cloud").and_then(|x| x.as_f64()), Some(1.0));
        assert_eq!(v.get("prompt_tokens").and_then(|x| x.as_f64()), Some(110.0));
        assert!((v.get("cloud_rate").and_then(|x| x.as_f64()).unwrap() - 0.5).abs() < 1e-9);
        assert!((v.get("cloud_cost_usd").and_then(|x| x.as_f64()).unwrap() - 0.0125).abs() < 1e-6);
    }

    #[test]
    fn test_gateway_fee_estimate_zero_and_non_finite() {
        // No cloud spend -> no purchase -> no fee. Non-finite spend (corrupt
        // log) must estimate as zero, never NaN/inf.
        for spend in [0.0, -1.0, f64::INFINITY, f64::NAN] {
            let f = gateway_fee_estimate(spend);
            assert_eq!(f.openrouter_usd, 0.0, "spend {spend}");
            assert_eq!(f.cloudflare_usd, 0.0, "spend {spend}");
        }
    }

    #[test]
    fn test_gateway_fee_estimate_minimum_applies_to_small_spend() {
        // $5 of spend: 5.5% is $0.275, below OpenRouter's $0.80 per-purchase
        // minimum, so the minimum is the fee (the report's "effective 16%"
        // case). Cloudflare has no published minimum: a flat 5%.
        let f = gateway_fee_estimate(5.0);
        assert!(
            (f.openrouter_usd - 0.80).abs() < 1e-9,
            "{}",
            f.openrouter_usd
        );
        assert!(
            (f.cloudflare_usd - 0.25).abs() < 1e-9,
            "{}",
            f.cloudflare_usd
        );
    }

    #[test]
    fn test_gateway_fee_estimate_percentage_above_minimum() {
        // $100 of spend: the percentage exceeds the minimum for both.
        let f = gateway_fee_estimate(100.0);
        assert!(
            (f.openrouter_usd - 5.50).abs() < 1e-9,
            "{}",
            f.openrouter_usd
        );
        assert!(
            (f.cloudflare_usd - 5.00).abs() < 1e-9,
            "{}",
            f.cloudflare_usd
        );
    }

    #[test]
    fn test_summary_to_json_includes_gateway_fee_estimates() {
        // The comparison values ride along in `stats --json`, computed from
        // the same cloud_cost_usd the summary already reports (additive
        // fields; the pre-existing fields are unchanged).
        let recs = vec![LoggedRecord {
            ts_secs: 0,
            route: "cloud".into(),
            prompt_tokens: 100,
            completion_tokens: 50,
            cost_usd: 100.0,
            logprob: None,
        }];
        let v = crate::json::parse(&summarize(&recs).to_json()).unwrap();
        assert_eq!(
            v.get("gateway_fee_avoided_openrouter_usd")
                .and_then(|x| x.as_f64()),
            Some(5.5)
        );
        assert_eq!(
            v.get("gateway_fee_avoided_cloudflare_usd")
                .and_then(|x| x.as_f64()),
            Some(5.0)
        );
        // Empty log: both estimates are present and zero.
        let v0 = crate::json::parse(&summarize(&[]).to_json()).unwrap();
        assert_eq!(
            v0.get("gateway_fee_avoided_openrouter_usd")
                .and_then(|x| x.as_f64()),
            Some(0.0)
        );
    }

    #[test]
    fn test_summary_to_json_empty_is_valid() {
        let json = summarize(&[]).to_json();
        let v = crate::json::parse(&json).expect("empty stats --json must be valid JSON");
        assert_eq!(v.get("total").and_then(|x| x.as_f64()), Some(0.0));
        assert_eq!(v.get("cloud_rate").and_then(|x| x.as_f64()), Some(0.0));
    }

    #[test]
    fn test_daily_summaries_groups_by_utc_day() {
        // IMP-48: records bucket by UTC day, using the same route buckets
        // fold_record uses (semantic_cache counts as cache).
        const DAY: u64 = 86_400;
        let rec = |ts: u64, route: &str, p: u64, c: u64, cost: f64| LoggedRecord {
            ts_secs: ts,
            route: route.into(),
            prompt_tokens: p,
            completion_tokens: c,
            cost_usd: cost,
            logprob: None,
        };
        let recs = vec![
            rec(DAY * 10, "local", 100, 50, 0.0),
            rec(DAY * 10 + 3600, "cloud", 20, 10, 0.02),
            rec(DAY * 10 + 7200, "semantic_cache", 5, 5, 0.0),
            rec(DAY * 11, "local", 7, 3, 0.0),
        ];
        let days = daily_summaries(&recs, 30);
        assert_eq!(days.len(), 2, "two distinct UTC days");
        assert_eq!(days[0].day_start_secs, DAY * 10, "ascending by day");
        assert_eq!(days[1].day_start_secs, DAY * 11);
        assert_eq!(days[0].local, 1);
        assert_eq!(days[0].cloud, 1);
        assert_eq!(days[0].cache, 1, "semantic_cache counts as cache");
        assert_eq!(days[0].prompt_tokens, 125);
        assert_eq!(days[0].completion_tokens, 65);
        assert!((days[0].cloud_cost_usd - 0.02).abs() < 1e-9);
        // Local-only token fields power the savings estimate (IMP-37).
        assert_eq!(days[0].local_prompt_tokens, 100);
        assert_eq!(days[0].local_completion_tokens, 50);
    }

    #[test]
    fn test_daily_summaries_keeps_most_recent_days() {
        const DAY: u64 = 86_400;
        let recs: Vec<LoggedRecord> = (0..10)
            .map(|i| LoggedRecord {
                ts_secs: DAY * (100 + i),
                route: "local".into(),
                prompt_tokens: 1,
                completion_tokens: 1,
                cost_usd: 0.0,
                logprob: None,
            })
            .collect();
        let days = daily_summaries(&recs, 3);
        assert_eq!(days.len(), 3, "truncated to max_days");
        assert_eq!(days[0].day_start_secs, DAY * 107, "most recent kept");
        assert_eq!(days[2].day_start_secs, DAY * 109);
        assert_eq!(daily_summaries(&recs, 0).len(), 10, "0 = no truncation");
        assert!(daily_summaries(&[], 30).is_empty());
    }

    #[test]
    fn test_daily_summaries_ignores_non_finite_cost() {
        // A corrupt log line must not turn a day's spend into NaN/inf.
        const DAY: u64 = 86_400;
        let recs = vec![
            LoggedRecord {
                ts_secs: DAY * 5,
                route: "cloud".into(),
                prompt_tokens: 10,
                completion_tokens: 5,
                cost_usd: 0.03,
                logprob: None,
            },
            LoggedRecord {
                ts_secs: DAY * 5,
                route: "cloud".into(),
                prompt_tokens: 1,
                completion_tokens: 1,
                cost_usd: f64::INFINITY,
                logprob: None,
            },
        ];
        let days = daily_summaries(&recs, 30);
        assert_eq!(days.len(), 1);
        assert!(days[0].cloud_cost_usd.is_finite());
        assert!((days[0].cloud_cost_usd - 0.03).abs() < 1e-9);
    }

    #[test]
    fn test_summary_accumulates_local_tokens_only() {
        // IMP-37: local_prompt/completion_tokens must sum ONLY local-route
        // tokens (they price the "savings from routing local" estimate). Cloud
        // and cache tokens must not leak in, or savings would be overstated.
        let recs = vec![
            LoggedRecord {
                ts_secs: 0,
                route: "local".into(),
                prompt_tokens: 1000,
                completion_tokens: 500,
                cost_usd: 0.0,
                logprob: None,
            },
            LoggedRecord {
                ts_secs: 0,
                route: "local".into(),
                prompt_tokens: 2000,
                completion_tokens: 1000,
                cost_usd: 0.0,
                logprob: None,
            },
            LoggedRecord {
                ts_secs: 0,
                route: "cloud".into(),
                prompt_tokens: 100,
                completion_tokens: 50,
                cost_usd: 0.01,
                logprob: None,
            },
            LoggedRecord {
                ts_secs: 0,
                route: "semantic_cache".into(),
                prompt_tokens: 999,
                completion_tokens: 999,
                cost_usd: 0.0,
                logprob: None,
            },
        ];
        let s = summarize(&recs);
        assert_eq!(s.local_prompt_tokens, 3000, "only local prompt tokens");
        assert_eq!(
            s.local_completion_tokens, 1500,
            "only local completion tokens"
        );
        // Global totals still include every route (unchanged behaviour).
        assert_eq!(s.prompt_tokens, 1000 + 2000 + 100 + 999);
        assert_eq!(s.completion_tokens, 500 + 1000 + 50 + 999);
    }

    #[test]
    fn test_format_cost_non_finite_is_zero() {
        assert_eq!(format_cost(f64::INFINITY), "0");
        assert_eq!(format_cost(f64::NEG_INFINITY), "0");
        assert_eq!(format_cost(f64::NAN), "0");
    }

    #[test]
    fn test_format_logprob_non_finite_is_zero() {
        assert_eq!(format_logprob(f64::INFINITY), "0");
        assert_eq!(format_logprob(f64::NEG_INFINITY), "0");
        assert_eq!(format_logprob(f64::NAN), "0");
    }

    #[test]
    fn test_to_jsonl_non_finite_cost_is_valid_json() {
        // A CostRecord with a non-finite cost (e.g. from upstream bug) must
        // still produce a valid JSON line — not "inf" or "NaN".
        let r = CostRecord {
            ts_secs: 1,
            route: "cloud",
            model: "m".to_string(),
            prompt_tokens: 1,
            completion_tokens: 1,
            cost_usd: f64::INFINITY,
            logprob: Some(f64::NAN),
        };
        let line = r.to_jsonl();
        assert!(
            crate::json::parse(&line).is_ok(),
            "line must be valid JSON: {line}"
        );
        assert!(!line.contains("inf"), "inf must not appear in JSONL");
        assert!(!line.contains("NaN"), "NaN must not appear in JSONL");
    }

    #[test]
    fn test_non_finite_records_do_not_poison_aggregates() {
        // A corrupt log line (inf/NaN) must not make the spend total or logprob
        // stats non-finite. inf cost is ignored; inf logprob is filtered out.
        let recs = vec![
            LoggedRecord {
                ts_secs: 0,
                route: "cloud".into(),
                prompt_tokens: 10,
                completion_tokens: 5,
                cost_usd: 0.02,
                logprob: Some(-0.5),
            },
            LoggedRecord {
                ts_secs: 0,
                route: "cloud".into(),
                prompt_tokens: 1,
                completion_tokens: 1,
                cost_usd: f64::INFINITY, // corrupt
                logprob: Some(f64::NAN), // corrupt
            },
        ];
        let s = summarize(&recs);
        assert!(s.cloud_cost_usd.is_finite());
        assert!((s.cloud_cost_usd - 0.02).abs() < 1e-9);
        let st = logprob_summary(&recs).unwrap();
        assert_eq!(st.count, 1); // only the finite logprob counts
        assert!(st.mean.is_finite());
        assert!((st.mean - (-0.5)).abs() < 1e-9);
    }
}
