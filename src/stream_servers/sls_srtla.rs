//! Native adapter for [sls-srtla](https://github.com/AlexanderWagnerDev/sls-srtla).
//!
//! Reads the server's own versioned statistics (`schema: "stats.v1"`) from
//! `GET /stats?key=<stats_key>` instead of the SLS or OpenIRL compatibility
//! shapes. The contract is documented in sls-srtla's `docs/STATISTICS.md`:
//!
//! - `publisher_connected` decides whether a publisher is live; an HTTP 200
//!   alone does not.
//! - `bitrate_kbps` is the payload bitrate of the last closed window. It is
//!   `null` during initial warm-up and becomes `0` after three configured
//!   windows without a closed sample on current servers.
//! - `rtt_ms` is libsrt's RTT of the publisher socket; `null` means unknown and
//!   is never treated as zero.
//! - Unknown fields are ignored. The publisher key and internal stream ID
//!   were removed from single-stream `stats.v1` bodies in sls-srtla 0.1.3;
//!   this adapter does not depend on either field.

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tracing::{error, trace, warn};

use super::{Bsl, StreamServersCommands, SwitchLogic, default_reqwest_client};
use crate::switcher::{SwitchType, Triggers};

/// The only schema this adapter understands.
pub const SUPPORTED_SCHEMA: &str = "stats.v1";

/// How long one stats request may take before the server counts as offline.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// A stats body is a few hundred bytes; anything far larger is not ours.
const MAX_BODY_BYTES: usize = 256 * 1024;

/// One stream's `stats.v1` body. Only the fields the adapter uses.
#[derive(Deserialize, Debug, Clone, PartialEq)]
pub struct Stat {
    pub schema: String,
    #[serde(default)]
    pub publisher_connected: bool,
    #[serde(default)]
    pub state: Option<String>,
    /// Payload bitrate over the last closed window, kbit/s.
    #[serde(default)]
    pub bitrate_kbps: Option<u64>,
    /// libsrt smoothed RTT of the publisher socket, ms.
    #[serde(default)]
    pub rtt_ms: Option<f64>,
    #[serde(default)]
    pub latency_ms: Option<u32>,
    #[serde(default)]
    pub buffer_ms: Option<u32>,
    /// Loss over the last closed window, percent.
    #[serde(default)]
    pub pkt_loss_rate: Option<f64>,
    #[serde(default)]
    pub pkt_dropped_total: Option<u64>,
    #[serde(default)]
    pub pkt_reorder_tolerance: Option<u64>,
    #[serde(default)]
    pub pkt_belated_total: Option<u64>,
    #[serde(default)]
    pub belated_avg_ms: Option<f64>,
    #[serde(default)]
    pub pkt_retrans_total: Option<u64>,
    #[serde(default)]
    pub uptime_s: Option<u64>,
    /// SRTLA links; absent for plain SRT.
    #[serde(default)]
    pub links: Option<Vec<Link>>,
}

/// One SRTLA link of a bonded publisher.
#[derive(Deserialize, Debug, Clone, PartialEq)]
pub struct Link {
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub stale: bool,
}

/// Why no usable stats were read.
#[derive(Debug, PartialEq)]
pub enum StatsError {
    Unreachable,
    Status(u16),
    TooLarge,
    Malformed,
    UnsupportedSchema(String),
}

impl Stat {
    /// Parse and validate a `stats.v1` body.
    pub fn parse(body: &[u8]) -> Result<Self, StatsError> {
        let stat: Stat = serde_json::from_slice(body).map_err(|_| StatsError::Malformed)?;
        if stat.schema != SUPPORTED_SCHEMA {
            return Err(StatsError::UnsupportedSchema(stat.schema));
        }
        Ok(stat)
    }

    /// The measured bitrate as `u32`, saturating; `None` while not measured.
    pub fn bitrate(&self) -> Option<u32> {
        self.bitrate_kbps
            .map(|b| u32::try_from(b).unwrap_or(u32::MAX))
    }

    /// RTT when it is a real measurement.
    pub fn rtt(&self) -> Option<f64> {
        self.rtt_ms
            .filter(|rtt| rtt.is_finite() && *rtt > 0.0)
            .filter(|_| self.publisher_connected && self.bitrate_kbps != Some(0))
    }

    /// Links that are not marked stale (not necessarily delivering unique media).
    pub fn active_links(&self) -> Option<usize> {
        self.links.as_ref().map(|links| {
            links
                .iter()
                .filter(|l| !l.stale && l.state.as_deref() != Some("stale"))
                .count()
        })
    }

    fn rtt_message(&self) -> String {
        match self.rtt() {
            Some(rtt) => format!(", {} ms RTT", rtt.round()),
            None => String::new(),
        }
    }

    /// The scene decision for these stats, with NOALBS' usual trigger order:
    /// offline and RTT-offline before low and RTT-low.
    pub fn decide(&self, triggers: &Triggers) -> SwitchType {
        if !self.publisher_connected {
            return SwitchType::Offline;
        }

        // No bitrate measurement yet: use NOALBS' existing Previous behavior
        // without assuming a fixed server-side window length.
        let Some(bitrate) = self.bitrate() else {
            return SwitchType::Previous;
        };

        if let Some(offline) = triggers.offline
            && bitrate > 0
            && bitrate <= offline
        {
            return SwitchType::Offline;
        }

        let rtt = self.rtt();

        if let Some(rtt_offline) = triggers.rtt_offline
            && let Some(rtt) = rtt
            && rtt >= rtt_offline.into()
        {
            return SwitchType::Offline;
        }

        if bitrate == 0 {
            return SwitchType::Offline;
        }

        if let Some(low) = triggers.low
            && bitrate <= low
        {
            return SwitchType::Low;
        }

        if let Some(rtt_trigger) = triggers.rtt
            && let Some(rtt) = rtt
            && rtt >= rtt_trigger.into()
        {
            return SwitchType::Low;
        }

        SwitchType::Normal
    }
}

/// The stats URL without query, fragment, credentials or sensitive path data.
pub fn redact_url(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(mut parsed) if matches!(parsed.scheme(), "http" | "https") && parsed.has_host() => {
            parsed.set_query(None);
            parsed.set_fragment(None);
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            if parsed.path() != "/stats" {
                parsed.set_path("/");
            }
            parsed.to_string()
        }
        _ => "<invalid stats url>".to_string(),
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlsSrtla {
    /// URL of the sls-srtla stats endpoint with the stream's stats key
    /// (ex; https://relay.example/stats?key=sts_REPLACE_ME )
    pub stats_url: String,

    /// Client to make HTTP requests with
    #[serde(skip, default = "default_reqwest_client")]
    pub client: reqwest::Client,
}

impl std::fmt::Debug for SlsSrtla {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlsSrtla")
            .field("stats_url", &redact_url(&self.stats_url))
            .finish_non_exhaustive()
    }
}

impl SlsSrtla {
    pub async fn fetch(&self) -> Result<Stat, StatsError> {
        let mut res = self
            .client
            .get(&self.stats_url)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|_| {
                // Error sources (including redirect failures) can embed secrets.
                error!(
                    "Stats page is unreachable ({})",
                    redact_url(&self.stats_url)
                );
                StatsError::Unreachable
            })?;

        let status = res.status();
        if status != reqwest::StatusCode::OK {
            // sls-srtla answers 404 for a wrong key and for an unknown stream.
            error!(
                "Error accessing stats page ({}): HTTP {}",
                redact_url(&self.stats_url),
                status.as_u16()
            );
            return Err(StatsError::Status(status.as_u16()));
        }

        if res
            .content_length()
            .is_some_and(|len| len > MAX_BODY_BYTES as u64)
        {
            error!("Stats body too large ({})", redact_url(&self.stats_url));
            return Err(StatsError::TooLarge);
        }

        let mut body = Vec::new();
        while let Some(chunk) = res.chunk().await.map_err(|_| {
            error!("Error reading stats ({})", redact_url(&self.stats_url));
            StatsError::Unreachable
        })? {
            if chunk.len() > MAX_BODY_BYTES - body.len() {
                error!("Stats body too large ({})", redact_url(&self.stats_url));
                return Err(StatsError::TooLarge);
            }
            body.extend_from_slice(&chunk);
        }

        let stat = Stat::parse(&body).inspect_err(|e| match e {
            StatsError::UnsupportedSchema(_) => warn!(
                "Unsupported stats schema ({}), expected {}",
                redact_url(&self.stats_url),
                SUPPORTED_SCHEMA
            ),
            _ => error!("Error parsing stats ({})", redact_url(&self.stats_url)),
        })?;

        // Only numeric/boolean diagnostics; never log untrusted response strings.
        trace!(
            publisher_connected = stat.publisher_connected,
            bitrate_kbps = ?stat.bitrate_kbps,
            rtt_ms = ?stat.rtt(),
            pkt_reorder_tolerance = ?stat.pkt_reorder_tolerance,
            pkt_belated_total = ?stat.pkt_belated_total,
            belated_avg_ms = ?stat.belated_avg_ms.filter(|v| v.is_finite()),
            pkt_retrans_total = ?stat.pkt_retrans_total,
            "sls-srtla stats"
        );
        Ok(stat)
    }

    /// Stats of a connected publisher; `None` when offline or unreadable.
    pub async fn get_stats(&self) -> Option<Stat> {
        self.fetch().await.ok().filter(|s| s.publisher_connected)
    }
}

#[async_trait]
#[typetag::serde]
impl SwitchLogic for SlsSrtla {
    /// Which scene to switch to
    async fn switch(&self, triggers: &Triggers) -> SwitchType {
        match self.fetch().await {
            Ok(stats) => stats.decide(triggers),
            Err(_) => SwitchType::Offline,
        }
    }
}

#[async_trait]
#[typetag::serde]
impl StreamServersCommands for SlsSrtla {
    async fn bitrate(&self) -> super::Bitrate {
        let Some(stats) = self.get_stats().await else {
            return super::Bitrate { message: None };
        };
        let Some(bitrate) = stats.bitrate() else {
            return super::Bitrate { message: None };
        };

        let message = format!("{} Kbps{}", bitrate, stats.rtt_message());
        super::Bitrate {
            message: Some(message),
        }
    }

    async fn source_info(&self) -> Option<String> {
        let stats = self.get_stats().await?;
        let bitrate = stats.bitrate()?;

        let mut parts = vec![format!("{} Kbps{}", bitrate, stats.rtt_message())];
        if let Some(latency) = stats.latency_ms {
            parts[0].push_str(&format!(" at {} ms latency", latency));
        }
        if let Some(loss) = stats.pkt_loss_rate.filter(|l| (0.0..=100.0).contains(l)) {
            parts.push(format!("loss {:.1}%", loss));
        }
        if let Some(dropped) = stats.pkt_dropped_total {
            parts.push(format!("server drops {}", dropped));
        }
        if let Some(links) = stats.active_links() {
            let total = stats.links.as_ref().map_or(0, Vec::len);
            parts.push(format!("{}/{} links", links, total));
        }

        Some(parts.join(" | "))
    }
}

#[typetag::serde]
impl Bsl for SlsSrtla {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: &str = r#"{"schema":"stats.v1",
        "bitrate_kbps":1699,"throughput_kbps":1706,"pkt_loss_total":12,
        "pkt_loss_rate":0.4,"pkt_rcv_drop_total":0,"pkt_dropped_total":0,"pkt_retrans_total":11,
        "pkt_reorder_distance":2,"pkt_reorder_tolerance":2,"pkt_belated_total":1,
        "belated_avg_ms":14.2,"rtt_ms":41.2,"latency_ms":2000,"buffer_ms":1986,
        "uptime_s":68,"players":1,"player_drops":[{"id":1,"packets_dropped":0}],
        "state":"live","publisher_connected":true,
        "health":0.99}"#;

    const BONDED: &str = r#"{"schema":"stats.v1",
        "bitrate_kbps":3000,"throughput_kbps":2900,"pkt_loss_total":0,
        "pkt_loss_rate":0.0,"pkt_rcv_drop_total":0,"pkt_dropped_total":0,"pkt_retrans_total":0,
        "pkt_reorder_distance":0,"pkt_reorder_tolerance":0,"pkt_belated_total":0,
        "belated_avg_ms":null,"rtt_ms":60.0,"latency_ms":2000,"buffer_ms":1990,
        "uptime_s":10,"players":0,"player_drops":[],"state":"live","publisher_connected":true,
        "links":[{"link_id":"0a1b2c3d","state":"active","stale":false,"age_ms":12,
        "uptime_s":60,"throughput_kbps":1000,"unique_kbps":null,"share_pct":null,
        "dup_pkts":0,"retrans_pkts":0,"jitter_ms":0.4,"owd_rel_ms":0.0,
        "rtt_est_ms":42.0,"rtt_est_method":"keepalive","ack_stride":10},
        {"link_id":"deadbeef","state":"stale","stale":true,"age_ms":3000,
        "uptime_s":60,"throughput_kbps":null,"unique_kbps":null,"share_pct":null,
        "dup_pkts":0,"retrans_pkts":0,"jitter_ms":null,"owd_rel_ms":null,
        "rtt_est_ms":null,"rtt_est_method":null,"ack_stride":10}],
        "health":1.0}"#;

    const OFFLINE: &str = r#"{"schema":"stats.v1",
        "bitrate_kbps":null,"throughput_kbps":null,"pkt_loss_total":0,
        "pkt_loss_rate":null,"pkt_rcv_drop_total":0,"pkt_dropped_total":0,"pkt_retrans_total":0,
        "pkt_reorder_distance":0,"pkt_reorder_tolerance":0,"pkt_belated_total":0,
        "belated_avg_ms":null,"rtt_ms":null,"latency_ms":2000,"buffer_ms":null,
        "uptime_s":0,"players":0,"player_drops":[],"state":"gone","publisher_connected":false,
        "health":null}"#;

    fn with(body: &str, field: &str, value: &str) -> Stat {
        let mut v: serde_json::Value = serde_json::from_str(body).unwrap();
        v[field] = serde_json::from_str(value).unwrap();
        Stat::parse(v.to_string().as_bytes()).unwrap()
    }

    fn triggers() -> Triggers {
        Triggers {
            low: Some(800),
            rtt: Some(2500),
            offline: Some(300),
            rtt_offline: Some(4000),
        }
    }

    #[test]
    fn parses_live_plain_srt() {
        let stat = Stat::parse(LIVE.as_bytes()).unwrap();
        assert!(stat.publisher_connected);
        assert_eq!(stat.bitrate(), Some(1699));
        assert_eq!(stat.rtt(), Some(41.2));
        assert_eq!(stat.links, None);
        assert_eq!(stat.decide(&triggers()), SwitchType::Normal);
    }

    #[test]
    fn parses_bonded_and_counts_only_active_links() {
        let stat = Stat::parse(BONDED.as_bytes()).unwrap();
        assert_eq!(stat.active_links(), Some(1));
        assert_eq!(stat.decide(&triggers()), SwitchType::Normal);
    }

    #[test]
    fn offline_body_is_offline() {
        let stat = Stat::parse(OFFLINE.as_bytes()).unwrap();
        assert_eq!(stat.decide(&triggers()), SwitchType::Offline);
    }

    #[test]
    fn draining_with_stale_bitrate_is_offline() {
        // publisher_connected decides, not a leftover bitrate.
        let mut stat = Stat::parse(LIVE.as_bytes()).unwrap();
        stat.publisher_connected = false;
        stat.state = Some("draining".into());
        assert_eq!(stat.decide(&triggers()), SwitchType::Offline);
    }

    #[test]
    fn connected_without_first_window_returns_previous() {
        let stat = with(LIVE, "bitrate_kbps", "null");
        assert_eq!(stat.decide(&triggers()), SwitchType::Previous);
    }

    #[test]
    fn connected_with_zero_bitrate_is_offline() {
        let stat = with(LIVE, "bitrate_kbps", "0");
        assert_eq!(stat.decide(&Triggers::default()), SwitchType::Offline);
    }

    #[test]
    fn bitrate_at_offline_trigger_is_offline_and_above_is_low() {
        assert_eq!(
            with(LIVE, "bitrate_kbps", "300").decide(&triggers()),
            SwitchType::Offline
        );
        assert_eq!(
            with(LIVE, "bitrate_kbps", "301").decide(&triggers()),
            SwitchType::Low
        );
    }

    #[test]
    fn bitrate_at_low_trigger_is_low_and_above_is_normal() {
        assert_eq!(
            with(LIVE, "bitrate_kbps", "800").decide(&triggers()),
            SwitchType::Low
        );
        assert_eq!(
            with(LIVE, "bitrate_kbps", "801").decide(&triggers()),
            SwitchType::Normal
        );
    }

    #[test]
    fn rtt_triggers_low_and_offline() {
        assert_eq!(
            with(LIVE, "rtt_ms", "2500.0").decide(&triggers()),
            SwitchType::Low
        );
        assert_eq!(
            with(LIVE, "rtt_ms", "4000.0").decide(&triggers()),
            SwitchType::Offline
        );
        assert_eq!(
            with(LIVE, "rtt_ms", "2499.9").decide(&triggers()),
            SwitchType::Normal
        );
    }

    #[test]
    fn null_rtt_never_triggers() {
        let stat = with(LIVE, "rtt_ms", "null");
        assert_eq!(stat.rtt(), None);
        assert_eq!(stat.decide(&triggers()), SwitchType::Normal);
    }

    #[test]
    fn negative_rtt_is_ignored() {
        assert_eq!(with(LIVE, "rtt_ms", "-1.0").rtt(), None);
    }

    #[test]
    fn zero_rtt_and_rtt_from_silent_publisher_are_not_measurements() {
        assert_eq!(with(LIVE, "rtt_ms", "0").rtt(), None);
        assert_eq!(with(LIVE, "bitrate_kbps", "0").rtt(), None);
    }

    #[test]
    fn optional_reorder_and_belated_metrics_do_not_change_switching() {
        let mut body: serde_json::Value = serde_json::from_str(BONDED).unwrap();
        let fields = body.as_object_mut().unwrap();
        for field in ["pkt_reorder_tolerance", "pkt_belated_total", "belated_avg_ms"] {
            fields.remove(field);
        }
        let old = Stat::parse(body.to_string().as_bytes()).unwrap();
        assert_eq!(old.pkt_belated_total, None);
        assert_eq!(old.decide(&triggers()), SwitchType::Normal);
        body["pkt_reorder_tolerance"] = serde_json::json!(12);
        body["pkt_belated_total"] = serde_json::json!(1000);
        body["belated_avg_ms"] = serde_json::json!(35.5);
        let stat = Stat::parse(body.to_string().as_bytes()).unwrap();
        assert_eq!(stat.pkt_reorder_tolerance, Some(12));
        assert_eq!(stat.pkt_belated_total, Some(1000));
        assert_eq!(stat.belated_avg_ms, Some(35.5));
        assert_eq!(stat.decide(&triggers()), SwitchType::Normal);
        body["pkt_belated_total"] = serde_json::Value::Null;
        assert_eq!(
            Stat::parse(body.to_string().as_bytes())
                .unwrap()
                .pkt_belated_total,
            None
        );
    }

    #[test]
    fn huge_bitrate_saturates() {
        let stat = with(LIVE, "bitrate_kbps", "99999999999");
        assert_eq!(stat.bitrate(), Some(u32::MAX));
        assert_eq!(stat.decide(&triggers()), SwitchType::Normal);
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let stat = with(LIVE, "some_future_field", r#"{"x":1}"#);
        assert_eq!(stat.bitrate(), Some(1699));
    }

    #[test]
    fn legacy_and_current_stats_have_identical_switching() {
        for fixture in [LIVE, BONDED, OFFLINE] {
            let current = Stat::parse(fixture.as_bytes()).unwrap();
            let mut legacy: serde_json::Value = serde_json::from_str(fixture).unwrap();
            let fields = legacy.as_object_mut().unwrap();
            assert!(!fields.contains_key("publisher"));
            assert!(!fields.contains_key("stream_id"));
            fields.remove("pkt_rcv_drop_total");
            fields.remove("player_drops");
            fields.insert("publisher".into(), serde_json::json!("live_example"));
            fields.insert("stream_id".into(), serde_json::json!(1));

            let legacy = Stat::parse(legacy.to_string().as_bytes()).unwrap();
            assert_eq!(legacy, current);
            assert_eq!(legacy.decide(&triggers()), current.decide(&triggers()));
        }
    }

    #[test]
    fn other_schema_is_rejected() {
        let body = LIVE.replace("stats.v1", "stats.v2");
        assert_eq!(
            Stat::parse(body.as_bytes()),
            Err(StatsError::UnsupportedSchema("stats.v2".into()))
        );
    }

    #[test]
    fn compatibility_shapes_are_rejected() {
        let sls = r#"{"status":"ok","publishers":{"live_x":{"bitrate":1699,"rtt":41.2}}}"#;
        let openirl = r#"{"status":"ok","publisher":{"bitrate":1699,"buffer":0}}"#;
        assert_eq!(Stat::parse(sls.as_bytes()), Err(StatsError::Malformed));
        assert_eq!(Stat::parse(openirl.as_bytes()), Err(StatsError::Malformed));
    }

    #[test]
    fn malformed_json_is_rejected() {
        assert_eq!(Stat::parse(b"{\"schema\":"), Err(StatsError::Malformed));
        assert_eq!(Stat::parse(b"<html>"), Err(StatsError::Malformed));
        assert_eq!(
            Stat::parse(br#"{"schema":"stats.v1","bitrate_kbps":"fast"}"#),
            Err(StatsError::Malformed)
        );
    }

    #[test]
    fn redact_url_drops_key_and_credentials() {
        assert_eq!(
            redact_url("https://user:pw@relay.example:8181/stats?key=sts_secret#frag"),
            "https://relay.example:8181/stats"
        );
        assert_eq!(redact_url("not a url sts_secret"), "<invalid stats url>");
        assert_eq!(redact_url("mailto:sts_secret"), "<invalid stats url>");
        assert_eq!(
            redact_url("https://relay.example/stats/live_secret?key=sts_secret"),
            "https://relay.example/"
        );
        let a = adapter("https://user:pw@relay.example/stats/live_secret?key=sts_secret".into());
        let debug = format!("{a:?}");
        assert!(!debug.contains("secret"));
        assert!(!debug.contains("user:pw"));
    }

    #[test]
    fn config_round_trips() {
        let json = r#"{"type":"SlsSrtla","statsUrl":"http://127.0.0.1:8181/stats?key=sts_x"}"#;
        let server: Box<dyn Bsl> = serde_json::from_str(json).unwrap();
        let back = serde_json::to_string(&server).unwrap();
        assert_eq!(back, json);
    }

    /// A one-shot HTTP server answering every request with `status` and `body`.
    async fn serve(status: u16, body: &'static str, delay: Duration) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                tokio::time::sleep(delay).await;
                let resp = format!(
                    "HTTP/1.1 {} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    status,
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{}/stats?key=sts_secret", addr)
    }

    fn adapter(url: String) -> SlsSrtla {
        SlsSrtla {
            stats_url: url,
            client: default_reqwest_client(),
        }
    }

    // Serve a raw HTTP response to exercise framing independently of Content-Length.
    async fn serve_raw(response: String) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let _ = sock.write_all(response.as_bytes()).await;
            }
        });
        format!("http://{}/stats?key=sts_secret", addr)
    }

    #[tokio::test]
    async fn response_body_limit_checks_actual_bytes_and_declared_length() {
        for size in [MAX_BODY_BYTES, MAX_BODY_BYTES + 1] {
            let body = format!("{LIVE}{}", " ".repeat(size - LIVE.len()));
            let response = format!("HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n{body}");
            let a = adapter(serve_raw(response).await);
            let result = a.fetch().await;
            if size == MAX_BODY_BYTES {
                assert!(result.is_ok());
            } else {
                assert_eq!(result, Err(StatsError::TooLarge));
            }
        }
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        let a = adapter(serve_raw(response).await);
        assert_eq!(a.fetch().await, Err(StatsError::TooLarge));
    }

    #[tokio::test]
    async fn chunked_body_cannot_exceed_limit() {
        let mut response = String::from(
            "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n",
        );
        let chunk = " ".repeat(MAX_BODY_BYTES / 2);
        for _ in 0..3 {
            response.push_str(&format!("{:x}\r\n{chunk}\r\n", chunk.len()));
        }
        response.push_str("0\r\n\r\n");
        let a = adapter(serve_raw(response).await);
        assert_eq!(a.fetch().await, Err(StatsError::TooLarge));
    }

    #[tokio::test]
    async fn live_server_answer_is_normal() {
        let a = adapter(serve(200, LIVE, Duration::ZERO).await);
        assert_eq!(a.switch(&triggers()).await, SwitchType::Normal);
        assert_eq!(
            a.bitrate().await.message.as_deref(),
            Some("1699 Kbps, 41 ms RTT")
        );
        assert_eq!(
            a.source_info().await.as_deref(),
            Some("1699 Kbps, 41 ms RTT at 2000 ms latency | loss 0.4% | server drops 0")
        );
    }

    #[tokio::test]
    async fn bonded_source_info_lists_links() {
        let a = adapter(serve(200, BONDED, Duration::ZERO).await);
        assert_eq!(
            a.source_info().await.as_deref(),
            Some("3000 Kbps, 60 ms RTT at 2000 ms latency | loss 0.0% | server drops 0 | 1/2 links")
        );
    }

    #[tokio::test]
    async fn offline_answer_has_no_bitrate_message() {
        let a = adapter(serve(200, OFFLINE, Duration::ZERO).await);
        assert_eq!(a.switch(&triggers()).await, SwitchType::Offline);
        assert_eq!(a.bitrate().await.message, None);
        assert_eq!(a.source_info().await, None);
    }

    #[tokio::test]
    async fn http_errors_are_offline() {
        for status in [404, 429, 500, 503] {
            let a = adapter(serve(status, r#"{"status":"error"}"#, Duration::ZERO).await);
            assert_eq!(a.fetch().await, Err(StatsError::Status(status)));
            assert_eq!(a.switch(&triggers()).await, SwitchType::Offline);
        }
    }

    #[tokio::test]
    async fn malformed_answer_is_offline() {
        let a = adapter(serve(200, "{not json", Duration::ZERO).await);
        assert_eq!(a.fetch().await, Err(StatsError::Malformed));
        assert_eq!(a.switch(&triggers()).await, SwitchType::Offline);
    }

    #[tokio::test]
    async fn unreachable_server_is_offline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let a = adapter(format!("http://{}/stats?key=sts_secret", addr));
        assert_eq!(a.fetch().await, Err(StatsError::Unreachable));
        assert_eq!(a.switch(&triggers()).await, SwitchType::Offline);
    }

    #[tokio::test]
    async fn slow_server_times_out_as_offline() {
        let a = adapter(serve(200, LIVE, REQUEST_TIMEOUT + Duration::from_secs(2)).await);
        assert_eq!(a.fetch().await, Err(StatsError::Unreachable));
    }
}
