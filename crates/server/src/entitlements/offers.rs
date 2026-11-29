//! The Plan page's offers: cetra-control's public plan list, cached on the cell, with the
//! org's checkout links (D-P-77). Self-hosted cells have no source and serve no offers.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use tokio::sync::Mutex;
use url::Url;

use crate::api::entitlements::{
    AddOnOffer, ComparisonCell, ComparisonRow, CreditTier, CreditTierRow, CreditsOffer, Feature,
    OfferLimits, OrgOffers, PlanOffer,
};
use crate::config::{PublicUrl, ServerConfig};
use crate::meta::orgs::OrgRow;
use crate::observability::heartbeat;

/// The largest plan list the cell reads.
const MAX_BODY_BYTES: usize = 256 * 1024;

/// How long a fetched list is served before the next fetch.
const FRESH: Duration = Duration::from_secs(10 * 60);

/// How long a failed fetch waits before the next attempt.
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// How far a time may lead `now` and still count as fresh. A waiter reads its clock before the
/// leader's fetch stamps `fetched_at`, so its `now` can trail `fetched_at` by a little.
const CLOCK_SLACK: Duration = Duration::from_secs(1);

/// The timeout of one fetch.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// The most plans a list may carry.
const MAX_PLANS: usize = 8;

/// The most add-ons a list may carry.
const MAX_ADD_ONS: usize = 4;

/// The most comparison rows a list may carry.
const MAX_ROWS: usize = 40;

/// The most points one plan or add-on may carry.
const MAX_POINTS: usize = 20;

/// The most credit tiers a list may carry.
const MAX_TIERS: usize = 8;

/// The longest text the cell accepts, in characters.
const MAX_TEXT_CHARS: usize = 200;

/// The highest price the cell accepts, in USD cents a month (one million dollars).
const MAX_PRICE_CENTS: u64 = 100_000_000;

/// The longest checkout `return` URL cetra-control accepts (its limit, ASCII bytes).
const MAX_RETURN_BYTES: usize = 180;

/// cetra-control's `GET /api/public/v1/plans` (D-P-77). Unknown fields are ignored.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PlanList {
    /// Must be 1.
    pub(crate) version: u32,
    pub(crate) plans: Vec<WirePlan>,
    #[serde(default)]
    pub(crate) recommended_plan: Option<String>,
    #[serde(default)]
    pub(crate) add_ons: Vec<WireAddOn>,
    #[serde(default)]
    pub(crate) credits: Option<WireCredits>,
    #[serde(default)]
    pub(crate) comparison: Vec<WireRow>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct WirePlan {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) price_cents: u64,
    pub(crate) paid: bool,
    pub(crate) limits: WireLimits,
    #[serde(default)]
    pub(crate) features: Vec<String>,
    #[serde(default)]
    pub(crate) points: Vec<String>,
}

/// `null` (or absent) = unlimited.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct WireLimits {
    #[serde(default)]
    pub(crate) units_included: Option<u64>,
    #[serde(default)]
    pub(crate) units_cap: Option<u64>,
    #[serde(default)]
    pub(crate) ingest_spans_per_sec: Option<u64>,
    #[serde(default)]
    pub(crate) data_access_days: Option<u64>,
    #[serde(default)]
    pub(crate) max_seats: Option<u64>,
    #[serde(default)]
    pub(crate) max_projects: Option<u64>,
    #[serde(default)]
    pub(crate) max_alert_rules: Option<u64>,
    #[serde(default)]
    pub(crate) max_active_online_rules: Option<u64>,
    #[serde(default)]
    pub(crate) max_active_issue_sources: Option<u64>,
    #[serde(default)]
    pub(crate) max_annotation_queues: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct WireAddOn {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) price_cents: u64,
    pub(crate) plans: Vec<String>,
    #[serde(default)]
    pub(crate) features: Vec<String>,
    #[serde(default)]
    pub(crate) points: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct WireCredits {
    pub(crate) tiers: Vec<WireTier>,
    /// Q's texts of the tiers, drawn as they are.
    pub(crate) rows: Vec<WireTierRow>,
    pub(crate) min_dollars: u64,
    pub(crate) max_dollars: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct WireTier {
    #[serde(default)]
    pub(crate) up_to: Option<u64>,
    pub(crate) cents_per_1000: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct WireTierRow {
    pub(crate) range: String,
    pub(crate) price: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct WireRow {
    pub(crate) key: String,
    pub(crate) label: String,
    pub(crate) cells: Vec<WireCell>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct WireCell {
    pub(crate) plan: String,
    pub(crate) text: String,
}

/// Why a plan list could not be read. Messages never carry the list's content.
#[derive(Debug, thiserror::Error)]
pub(crate) enum OffersError {
    #[error("plan list request failed")]
    Request(#[source] reqwest::Error),
    #[error("plan list answered {0}")]
    Status(u16),
    #[error("plan list is larger than 256 KiB")]
    TooLarge,
    #[error("plan list is not valid JSON of the expected shape")]
    Decode,
    #[error("plan list is invalid: {0}")]
    Invalid(&'static str),
}

/// The cell's copy of cetra-control's plan list (D-P-77).
pub(crate) struct Offers {
    /// `None` when the cell has no `control_plane_url` (self-hosted), or in restore mode.
    source: Option<Source>,
    cache: Mutex<Cache>,
}

struct Source {
    client: reqwest::Client,
    /// `control_plane_url`, no trailing slash.
    base: String,
    /// `{base}/api/public/v1/plans`.
    url: String,
}

#[derive(Default)]
struct Cache {
    list: Option<Arc<PlanList>>,
    /// Clock time of the last successful fetch, ns.
    fetched_at: Option<i64>,
    /// Clock time of the last failed attempt, ns. Set only after a fetch returns an error, so a
    /// fetch cancelled mid-way leaves no mark and the next request retries at once.
    tried_at: Option<i64>,
}

impl Offers {
    pub(crate) fn new(config: &ServerConfig) -> Self {
        Self {
            source: source_for(config),
            cache: Mutex::new(Cache::default()),
        }
    }

    /// The control plane's base URL; `None` without a source.
    pub(crate) fn base(&self) -> Option<&str> {
        self.source.as_ref().map(|source| source.base.as_str())
    }

    /// The plan list, fetched when stale. `None`: no source, or no fetch has succeeded yet.
    pub(crate) async fn get(&self, now_ns: i64) -> Option<Arc<PlanList>> {
        let source = self.source.as_ref()?;
        let mut cache = self.cache.lock().await;
        if within(cache.fetched_at, now_ns, FRESH) {
            return cache.list.clone();
        }
        if within(cache.tried_at, now_ns, RETRY_AFTER) {
            return cache.list.clone();
        }
        match fetch(source).await {
            Ok(list) => {
                cache.list = Some(Arc::new(list));
                cache.fetched_at = Some(now_ns);
            }
            Err(error) => {
                tracing::warn!(error = %error, "plan list: fetch failed");
                cache.tried_at = Some(now_ns);
            }
        }
        cache.list.clone()
    }
}

fn source_for(config: &ServerConfig) -> Option<Source> {
    let entitlements = &config.entitlements;
    let raw = entitlements.control_plane_url.as_deref()?;
    if !entitlements.control_plane || config.restore_mode {
        return None;
    }
    let client = match heartbeat::client(REQUEST_TIMEOUT) {
        Ok(client) => client,
        Err(_) => {
            tracing::warn!("plan list: no HTTP client");
            return None;
        }
    };
    let base = raw.trim_end_matches('/').to_owned();
    let url = format!("{base}/api/public/v1/plans");
    Some(Source { client, base, url })
}

/// Whether `at` is within `window` before `now`. A time up to `CLOCK_SLACK` after `now` still
/// counts (a waiter's `now` can trail the leader's `fetched_at`); a later one means the clock
/// went back, and is not within it.
fn within(at: Option<i64>, now_ns: i64, window: Duration) -> bool {
    let (Some(at), Ok(window_ns), Ok(slack_ns)) = (
        at,
        i64::try_from(window.as_nanos()),
        i64::try_from(CLOCK_SLACK.as_nanos()),
    ) else {
        return false;
    };
    matches!(now_ns.checked_sub(at), Some(age) if age > -slack_ns && age < window_ns)
}

async fn fetch(source: &Source) -> Result<PlanList, OffersError> {
    let mut response = source
        .client
        .get(&source.url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(OffersError::Request)?;
    let status = response.status();
    if !status.is_success() {
        return Err(OffersError::Status(status.as_u16()));
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_BODY_BYTES as u64)
    {
        return Err(OffersError::TooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(OffersError::Request)? {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(OffersError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    let list: PlanList = serde_json::from_slice(&body).map_err(|_| OffersError::Decode)?;
    validate(&list)?;
    Ok(list)
}

/// An id cetra-control may use: `^[a-z0-9_-]{1,32}$`.
fn valid_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// A text of 1 to 200 characters.
fn valid_text(text: &str) -> bool {
    (1..=MAX_TEXT_CHARS).contains(&text.chars().count())
}

fn valid_texts(texts: &[String]) -> bool {
    texts.len() <= MAX_POINTS && texts.iter().all(|text| valid_text(text))
}

fn invalid(rule: &'static str) -> OffersError {
    OffersError::Invalid(rule)
}

/// Refuses a whole list when any rule breaks (D-P-77): a partial page would mislead.
fn validate(list: &PlanList) -> Result<(), OffersError> {
    if list.version != 1 {
        return Err(invalid("version is not 1"));
    }
    if list.plans.is_empty() || list.plans.len() > MAX_PLANS {
        return Err(invalid("plan count is out of range"));
    }
    let mut plan_ids = HashSet::new();
    for (index, plan) in list.plans.iter().enumerate() {
        if !valid_id(&plan.id) {
            return Err(invalid("plan id is malformed"));
        }
        if !plan_ids.insert(plan.id.as_str()) {
            return Err(invalid("plan id is repeated"));
        }
        if !valid_text(&plan.name) || !valid_texts(&plan.points) {
            return Err(invalid("plan text is out of range"));
        }
        if index == 0 {
            if plan.id != "free" || plan.paid || plan.price_cents != 0 {
                return Err(invalid("the first plan must be free"));
            }
        } else if !plan.paid || !(1..=MAX_PRICE_CENTS).contains(&plan.price_cents) {
            return Err(invalid("a paid plan needs a price"));
        }
    }
    if list
        .recommended_plan
        .as_deref()
        .is_some_and(|recommended| !plan_ids.contains(recommended))
    {
        return Err(invalid("the recommended plan is not in the list"));
    }
    if list.add_ons.len() > MAX_ADD_ONS {
        return Err(invalid("too many add-ons"));
    }
    let mut add_on_ids = HashSet::new();
    for add_on in &list.add_ons {
        if !valid_id(&add_on.id) || !add_on_ids.insert(add_on.id.as_str()) {
            return Err(invalid("add-on id is malformed or repeated"));
        }
        if !valid_text(&add_on.name) || !valid_texts(&add_on.points) {
            return Err(invalid("add-on text is out of range"));
        }
        if !(1..=MAX_PRICE_CENTS).contains(&add_on.price_cents) {
            return Err(invalid("add-on price is out of range"));
        }
        let mut seen = HashSet::new();
        for plan in &add_on.plans {
            if !plan_ids.contains(plan.as_str()) || !seen.insert(plan.as_str()) {
                return Err(invalid("add-on names an unknown or repeated plan"));
            }
        }
    }
    if list.comparison.len() > MAX_ROWS {
        return Err(invalid("too many comparison rows"));
    }
    for row in &list.comparison {
        if !valid_text(&row.label) || row.cells.len() != list.plans.len() {
            return Err(invalid("comparison row does not match the plans"));
        }
        for (cell, plan) in row.cells.iter().zip(&list.plans) {
            if cell.plan != plan.id || !valid_text(&cell.text) {
                return Err(invalid("comparison cell does not match its plan"));
            }
        }
    }
    if let Some(credits) = &list.credits {
        validate_credits(credits)?;
    }
    Ok(())
}

fn validate_credits(credits: &WireCredits) -> Result<(), OffersError> {
    let tiers = &credits.tiers;
    if tiers.is_empty() || tiers.len() > MAX_TIERS {
        return Err(invalid("credit tier count is out of range"));
    }
    let last = tiers.len() - 1;
    let mut previous: Option<u64> = None;
    for (index, tier) in tiers.iter().enumerate() {
        if !tier.cents_per_1000.is_finite() || tier.cents_per_1000 < 0.0 {
            return Err(invalid("credit price is not a price"));
        }
        match (index == last, tier.up_to) {
            (true, Some(_)) => return Err(invalid("the last credit tier has an end")),
            (false, None) => return Err(invalid("a credit tier has no end")),
            (false, Some(up_to)) => {
                if previous.is_some_and(|before| up_to <= before) {
                    return Err(invalid("credit tiers do not increase"));
                }
                previous = Some(up_to);
            }
            (true, None) => {}
        }
    }
    if credits.rows.len() != tiers.len()
        || credits
            .rows
            .iter()
            .any(|row| !valid_text(&row.range) || !valid_text(&row.price))
    {
        return Err(invalid("credit rows do not match the tiers"));
    }
    if credits.min_dollars < 1 || credits.min_dollars > credits.max_dollars {
        return Err(invalid("credit bounds are out of range"));
    }
    Ok(())
}

/// The org's offers: the plan list with the checkout links the caller may use (D-P-77).
pub(crate) fn org_offers(
    list: &PlanList,
    base: &str,
    public_url: &PublicUrl,
    org: &OrgRow,
    owner: bool,
) -> OrgOffers {
    let org_id = org.id.to_string();
    let return_url = public_url.join(&format!("/{}/settings/plan", org.slug));
    // Q takes a `return` of at most 180 ASCII characters; a longer one is left out, so the
    // user stays on cetra-control after Checkout (D-P-77).
    let return_pair =
        (return_url.is_ascii() && return_url.len() <= MAX_RETURN_BYTES).then_some(return_url);
    let checkout = |pairs: &[(&str, &str)]| -> Option<String> {
        let mut query: Vec<(&str, &str)> = pairs.to_vec();
        if let Some(return_url) = &return_pair {
            query.push(("return", return_url.as_str()));
        }
        let target = format!("{base}/orgs/{org_id}/checkout");
        Url::parse_with_params(&target, query)
            .ok()
            .map(|url| url.to_string())
    };

    let plans = list
        .plans
        .iter()
        .map(|plan| PlanOffer {
            id: plan.id.clone(),
            name: plan.name.clone(),
            price_cents: plan.price_cents,
            paid: plan.paid,
            limits: offer_limits(&plan.limits),
            features: features(&plan.features),
            points: plan.points.clone(),
            checkout_url: (owner && plan.paid)
                .then(|| checkout(&[("plan", plan.id.as_str())]))
                .flatten(),
        })
        .collect();
    let add_ons = list
        .add_ons
        .iter()
        .map(|add_on| AddOnOffer {
            id: add_on.id.clone(),
            name: add_on.name.clone(),
            price_cents: add_on.price_cents,
            plans: add_on.plans.clone(),
            features: features(&add_on.features),
            points: add_on.points.clone(),
            checkout_url: owner
                .then(|| checkout(&[("add_on", add_on.id.as_str())]))
                .flatten(),
        })
        .collect();
    let credits = list.credits.as_ref().map(|credits| CreditsOffer {
        tiers: credits
            .tiers
            .iter()
            .map(|tier| CreditTier {
                up_to: tier.up_to,
                cents_per_1000: tier.cents_per_1000,
            })
            .collect(),
        rows: credits
            .rows
            .iter()
            .map(|row| CreditTierRow {
                range: row.range.clone(),
                price: row.price.clone(),
            })
            .collect(),
        min_dollars: credits.min_dollars,
        max_dollars: credits.max_dollars,
        buy_url: owner.then(|| checkout(&[("credits", "")])).flatten(),
    });
    let comparison = list
        .comparison
        .iter()
        .map(|row| ComparisonRow {
            key: row.key.clone(),
            label: row.label.clone(),
            cells: row
                .cells
                .iter()
                .map(|cell| ComparisonCell {
                    plan: cell.plan.clone(),
                    text: cell.text.clone(),
                })
                .collect(),
        })
        .collect();

    OrgOffers {
        plans,
        recommended_plan: list.recommended_plan.clone(),
        add_ons,
        credits,
        comparison,
        billing_url: format!("{base}/orgs/{org_id}/billing"),
        can_buy: owner,
    }
}

fn offer_limits(limits: &WireLimits) -> OfferLimits {
    OfferLimits {
        units_included: limits.units_included,
        units_cap: limits.units_cap,
        ingest_spans_per_sec: limits.ingest_spans_per_sec,
        data_access_days: limits.data_access_days,
        max_seats: limits.max_seats,
        max_projects: limits.max_projects,
        max_alert_rules: limits.max_alert_rules,
        max_active_online_rules: limits.max_active_online_rules,
        max_active_issue_sources: limits.max_active_issue_sources,
        max_annotation_queues: limits.max_annotation_queues,
    }
}

/// The cell features named in `names`; names this build does not know are dropped.
fn features(names: &[String]) -> Vec<Feature> {
    names
        .iter()
        .filter_map(|name| Feature::from_name(name))
        .collect()
}

/// A plan list in cetra-control's wire shape, with an unknown field and an unknown feature.
#[cfg(test)]
pub(crate) const LIST_JSON: &str = r#"{
  "version": 1,
  "extra_field": true,
  "plans": [
    {"id": "free", "name": "Free", "price_cents": 0, "paid": false,
     "limits": {"units_included": 100000, "units_cap": 100000, "ingest_spans_per_sec": 200,
                "data_access_days": 30, "max_seats": 1, "max_projects": 1, "max_alert_rules": 1,
                "max_active_online_rules": 1, "max_active_issue_sources": 1,
                "max_annotation_queues": 1},
     "features": [], "points": ["100,000 units a month"]},
    {"id": "starter", "name": "Starter", "price_cents": 3000, "paid": true,
     "limits": {"units_included": 200000, "ingest_spans_per_sec": 2000, "data_access_days": 120,
                "max_alert_rules": 20, "max_active_online_rules": 10,
                "max_active_issue_sources": 3, "max_annotation_queues": 3},
     "features": [], "points": ["200,000 units included, then pay as you go"]},
    {"id": "pro", "name": "Pro", "price_cents": 15000, "paid": true,
     "limits": {"units_included": 400000, "ingest_spans_per_sec": 20000,
                "data_access_days": 1825, "max_seats": null, "max_projects": null},
     "features": ["retention_management", "not_a_feature"],
     "points": ["Everything in Starter"]}
  ],
  "recommended_plan": "pro",
  "add_ons": [
    {"id": "teams", "name": "Teams", "price_cents": 30000, "plans": ["pro"],
     "features": ["project_roles"], "points": ["Project roles"]}
  ],
  "credits": {
    "tiers": [{"up_to": 10000000, "cents_per_1000": 4.0}, {"cents_per_1000": 2.0}],
    "rows": [{"range": "Up to 10M", "price": "$0.04 per 1,000"},
             {"range": "Above 10M", "price": "$0.02 per 1,000"}],
    "min_dollars": 50,
    "max_dollars": 10000
  },
  "comparison": [
    {"key": "price", "label": "Price", "cells": [
      {"plan": "free", "text": "$0"}, {"plan": "starter", "text": "$30"},
      {"plan": "pro", "text": "$150"}]}
  ]
}"#;

/// A stub cetra-control on 127.0.0.1: it answers every connection with the reply it holds and
/// counts the connections. Tests change the reply with [`Stub::set`].
#[cfg(test)]
pub(crate) mod stub {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// A status line and headers (ending in a blank line), then a body.
    #[derive(Clone)]
    pub(crate) struct Reply {
        pub(crate) head: String,
        pub(crate) body: Vec<u8>,
    }

    impl Reply {
        /// A JSON answer with a `Content-Length`.
        pub(crate) fn json(status: u16, body: &str) -> Self {
            Self {
                head: format!(
                    "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                ),
                body: body.as_bytes().to_vec(),
            }
        }
    }

    pub(crate) struct Stub {
        /// `http://127.0.0.1:<port>`.
        pub(crate) base: String,
        reply: Arc<Mutex<Reply>>,
        /// Connections accepted so far.
        pub(crate) hits: Arc<AtomicUsize>,
    }

    impl Stub {
        pub(crate) fn set(&self, reply: Reply) {
            *self
                .reply
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = reply;
        }
    }

    pub(crate) async fn serve(reply: Reply) -> Stub {
        serve_slow(reply, Duration::ZERO, 0).await
    }

    /// Like [`serve`], but the first `slow` connections are answered only after `wait`.
    pub(crate) async fn serve_slow(reply: Reply, wait: Duration, slow: usize) -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let reply = Arc::new(Mutex::new(reply));
        let hits = Arc::new(AtomicUsize::new(0));
        let (held, counter) = (reply.clone(), hits.clone());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let index = counter.fetch_add(1, Ordering::SeqCst);
                let current = held
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let delay = (index < slow).then_some(wait);
                tokio::spawn(async move {
                    if let Some(delay) = delay {
                        tokio::time::sleep(delay).await;
                    }
                    let mut seen = Vec::new();
                    let mut buf = [0u8; 4096];
                    while !seen.windows(4).any(|window| window == b"\r\n\r\n") {
                        match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => seen.extend_from_slice(&buf[..n]),
                        }
                    }
                    let _ = socket.write_all(current.head.as_bytes()).await;
                    let _ = socket.write_all(&current.body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Stub {
            base: format!("http://{addr}"),
            reply,
            hits,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::stub::{Reply, serve, serve_slow};
    use super::*;
    use crate::test_support::{capture_logs, default_config};
    use std::sync::atomic::Ordering;

    const SEC: i64 = 1_000_000_000;
    const MIN: i64 = 60 * SEC;
    const NOW: i64 = 1_000_000_000_000_000_000;

    fn config(base: Option<&str>) -> ServerConfig {
        let dir = tempfile::tempdir().unwrap();
        let mut config = default_config(dir.path());
        config.entitlements.control_plane = true;
        config.entitlements.upgrade_url = Some("https://app.example.com/orgs/{org}/billing".into());
        config.entitlements.control_plane_url = base.map(str::to_owned);
        config
    }

    fn list() -> PlanList {
        serde_json::from_str(LIST_JSON).unwrap()
    }

    /// The rule `mutate` breaks, which must be refused.
    fn refused(mutate: impl FnOnce(&mut PlanList)) -> &'static str {
        let mut list = list();
        mutate(&mut list);
        match validate(&list) {
            Err(OffersError::Invalid(rule)) => rule,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn validate_accepts_the_fixture_list() {
        validate(&list()).unwrap();
    }

    #[test]
    fn unknown_fields_and_features_are_ignored() {
        let list = list();
        assert_eq!(
            features(&list.plans[2].features),
            vec![Feature::RetentionManagement]
        );
        assert_eq!(list.plans.len(), 3);
    }

    #[test]
    fn validate_refuses_version_2() {
        assert_eq!(refused(|l| l.version = 2), "version is not 1");
    }

    #[test]
    fn validate_refuses_a_list_without_free_first() {
        assert_eq!(
            refused(|l| l.plans.swap(0, 1)),
            "the first plan must be free"
        );
    }

    #[test]
    fn validate_refuses_paid_free_or_free_paid() {
        // A second plan that is not paid.
        assert_eq!(
            refused(|l| l.plans[1].paid = false),
            "a paid plan needs a price"
        );
        // A paid plan at 0 cents.
        assert_eq!(
            refused(|l| l.plans[2].price_cents = 0),
            "a paid plan needs a price"
        );
        // Free that is paid.
        assert_eq!(
            refused(|l| l.plans[0].paid = true),
            "the first plan must be free"
        );
    }

    #[test]
    fn validate_refuses() {
        assert_eq!(refused(|l| l.plans.clear()), "plan count is out of range");
        assert_eq!(
            refused(|l| {
                let extra = l.plans[1].clone();
                l.plans.resize(9, extra);
            }),
            "plan count is out of range"
        );
        assert_eq!(
            refused(|l| l.plans[1].id = "Bad Id".into()),
            "plan id is malformed"
        );
        assert_eq!(
            refused(|l| l.plans[2].id = "starter".into()),
            "plan id is repeated"
        );
        assert_eq!(
            refused(|l| l.add_ons[0].plans = vec!["nope".into()]),
            "add-on names an unknown or repeated plan"
        );
        assert_eq!(
            refused(|l| l.recommended_plan = Some("nope".into())),
            "the recommended plan is not in the list"
        );
        assert_eq!(
            refused(|l| {
                l.comparison[0].cells.pop();
            }),
            "comparison row does not match the plans"
        );
        assert_eq!(
            refused(|l| l.comparison[0].cells.swap(0, 1)),
            "comparison cell does not match its plan"
        );
        assert_eq!(
            refused(|l| l.plans[1].points = vec![String::new()]),
            "plan text is out of range"
        );
        assert_eq!(
            refused(|l| l.comparison[0].label = "x".repeat(201)),
            "comparison row does not match the plans"
        );
        assert_eq!(
            refused(|l| l.plans[0].points = vec!["x".into(); 21]),
            "plan text is out of range"
        );
        assert_eq!(
            refused(|l| {
                let tier = WireTier {
                    up_to: Some(5_000_000),
                    cents_per_1000: 3.0,
                };
                let credits = l.credits.as_mut().unwrap();
                credits.tiers.insert(1, tier);
                credits.rows.insert(
                    1,
                    WireTierRow {
                        range: "x".into(),
                        price: "y".into(),
                    },
                );
            }),
            "credit tiers do not increase"
        );
        assert_eq!(
            refused(|l| l.credits.as_mut().unwrap().tiers[1].up_to = Some(20_000_000)),
            "the last credit tier has an end"
        );
        assert_eq!(
            refused(|l| l.credits.as_mut().unwrap().tiers[1].cents_per_1000 = f64::NAN),
            "credit price is not a price"
        );
        assert_eq!(
            refused(|l| {
                l.credits.as_mut().unwrap().rows.pop();
            }),
            "credit rows do not match the tiers"
        );
        assert_eq!(
            refused(|l| l.credits.as_mut().unwrap().min_dollars = 20_000),
            "credit bounds are out of range"
        );
        assert_eq!(
            refused(|l| l.add_ons[0].price_cents = 0),
            "add-on price is out of range"
        );
    }

    #[test]
    fn validate_refuses_a_bad_add_on_id() {
        assert_eq!(
            refused(|l| l.add_ons[0].id = "Teams!".into()),
            "add-on id is malformed or repeated"
        );
    }

    #[tokio::test]
    async fn get_fetches_once_while_fresh() {
        let stub = serve(Reply::json(200, LIST_JSON)).await;
        let offers = Offers::new(&config(Some(&stub.base)));
        assert!(offers.get(NOW).await.is_some());
        assert!(offers.get(NOW + 9 * MIN).await.is_some());
        assert_eq!(stub.hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn get_refetches_after_ten_minutes() {
        let stub = serve(Reply::json(200, LIST_JSON)).await;
        let offers = Offers::new(&config(Some(&stub.base)));
        offers.get(NOW).await.unwrap();
        offers.get(NOW + 10 * MIN).await.unwrap();
        assert_eq!(stub.hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_clock_that_went_back_refetches() {
        let stub = serve(Reply::json(200, LIST_JSON)).await;
        let offers = Offers::new(&config(Some(&stub.base)));
        offers.get(NOW + 60 * MIN).await.unwrap();
        offers.get(NOW).await.unwrap();
        assert_eq!(stub.hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn concurrent_gets_fetch_once() {
        let stub = serve_slow(
            Reply::json(200, LIST_JSON),
            Duration::from_millis(200),
            usize::MAX,
        )
        .await;
        let offers = Offers::new(&config(Some(&stub.base)));
        let (a, b, c, d) = tokio::join!(
            offers.get(NOW),
            offers.get(NOW),
            offers.get(NOW),
            offers.get(NOW)
        );
        for list in [a, b, c, d] {
            assert!(list.is_some());
        }
        assert_eq!(stub.hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_cancelled_fetch_is_retried_at_once() {
        // The first connection is never answered within the test; the later ones are.
        let stub = serve_slow(Reply::json(200, LIST_JSON), Duration::from_secs(30), 1).await;
        let offers = Offers::new(&config(Some(&stub.base)));
        let first = tokio::time::timeout(Duration::from_millis(100), offers.get(NOW)).await;
        assert!(first.is_err(), "the first fetch should still be waiting");
        assert!(offers.get(NOW).await.is_some());
        assert_eq!(stub.hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_waiter_slightly_before_the_fetch_is_fresh() {
        let stub = serve(Reply::json(200, LIST_JSON)).await;
        let offers = Offers::new(&config(Some(&stub.base)));
        offers.get(NOW).await.unwrap();
        assert!(offers.get(NOW - SEC / 2).await.is_some());
        assert_eq!(stub.hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_failed_fetch_serves_the_last_good_copy() {
        let stub = serve(Reply::json(200, LIST_JSON)).await;
        let offers = Offers::new(&config(Some(&stub.base)));
        assert!(offers.get(NOW).await.is_some());
        stub.set(Reply::json(500, "{}"));
        let kept = offers.get(NOW + 10 * MIN).await;
        assert_eq!(kept.map(|list| list.plans.len()), Some(3));
        assert_eq!(stub.hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_failed_fetch_is_retried_after_a_minute_not_before() {
        let stub = serve(Reply::json(500, "{}")).await;
        let offers = Offers::new(&config(Some(&stub.base)));
        assert!(offers.get(NOW).await.is_none());
        assert!(offers.get(NOW + MIN - SEC).await.is_none());
        assert_eq!(stub.hits.load(Ordering::SeqCst), 1);
        stub.set(Reply::json(200, LIST_JSON));
        assert!(offers.get(NOW + MIN).await.is_some());
        assert_eq!(stub.hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_body_over_256_kib_is_refused() {
        let big = " ".repeat(MAX_BODY_BYTES + 1);
        // With a Content-Length.
        let stub = serve(Reply::json(200, &big)).await;
        let offers = Offers::new(&config(Some(&stub.base)));
        let source = offers.source.as_ref().unwrap();
        assert!(matches!(fetch(source).await, Err(OffersError::TooLarge)));
        // Without one: the body ends when the connection closes.
        let stub = serve(Reply {
            head: "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".into(),
            body: big.into_bytes(),
        })
        .await;
        let offers = Offers::new(&config(Some(&stub.base)));
        let source = offers.source.as_ref().unwrap();
        assert!(matches!(fetch(source).await, Err(OffersError::TooLarge)));
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let stub = serve(Reply {
            head: "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
            body: Vec::new(),
        })
        .await;
        let offers = Offers::new(&config(Some(&stub.base)));
        let source = offers.source.as_ref().unwrap();
        assert!(matches!(fetch(source).await, Err(OffersError::Status(302))));
    }

    #[test]
    fn no_source_without_control_plane_url() {
        assert!(Offers::new(&config(None)).base().is_none());
        let mut plain = config(Some("https://app.example.com"));
        plain.entitlements.control_plane = false;
        assert!(Offers::new(&plain).base().is_none());
    }

    #[tokio::test]
    async fn no_source_in_restore_mode() {
        let mut restored = config(Some("https://app.example.com"));
        restored.restore_mode = true;
        let offers = Offers::new(&restored);
        assert!(offers.base().is_none());
        assert!(offers.get(NOW).await.is_none());
    }

    #[tokio::test]
    async fn the_fetch_error_logs_no_content() {
        let stub = serve(Reply::json(
            200,
            r#"{"version": 1, "plans": "PLANTED-SECRET-TEXT"}"#,
        ))
        .await;
        let offers = Offers::new(&config(Some(&stub.base)));
        let (list, logs) = capture_logs(offers.get(NOW)).await;
        assert!(list.is_none());
        assert!(logs.contains("plan list: fetch failed"), "{logs}");
        assert!(!logs.contains("PLANTED"), "{logs}");
    }

    #[test]
    fn features_drop_unknown_names() {
        assert_eq!(
            features(&["project_roles".into(), "nope".into()]),
            vec![Feature::ProjectRoles]
        );
    }
}
