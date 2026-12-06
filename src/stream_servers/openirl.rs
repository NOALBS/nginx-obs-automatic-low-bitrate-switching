use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{error, trace};

use super::{Bsl, StreamServersCommands, SwitchLogic, default_reqwest_client};
use crate::switcher::{SwitchType, Triggers};

#[derive(Deserialize, Debug)]
pub struct Stat {
    pub bitrate: u32,
    pub buffer: u32,
    pub dropped_pkts: u64,
    /// Not reported for RTMP ingest connections
    #[serde(default)]
    pub latency: Option<u16>,
    /// Not reported for bonded connections, see `peers` instead
    #[serde(default)]
    pub rtt: Option<f64>,
    pub uptime: u64,
    /// Individual links of a bonded connection
    #[serde(default)]
    pub peers: Vec<Peer>,
}

#[derive(Deserialize, Debug)]
pub struct Peer {
    /// Not reported per peer for RIST, see `throughput` instead
    #[serde(default)]
    pub bitrate: Option<u32>,
    #[serde(default)]
    pub throughput: Option<u32>,
    /// Not reported per peer by every SLS version (e.g. srtla-receiver 1.2.0)
    #[serde(default)]
    pub rtt: Option<f64>,
}

impl Peer {
    /// Weight of this peer for the RTT average: its bitrate, or its
    /// throughput when no bitrate is reported (RIST)
    fn weight(&self) -> u32 {
        self.bitrate.or(self.throughput).unwrap_or(0)
    }
}

impl Stat {
    /// RTT of the connection, for bonded connections the bitrate-weighted
    /// (throughput-weighted for RIST) average of all active peers with a valid RTT
    pub fn rtt(&self) -> Option<f64> {
        if let Some(rtt) = self.rtt {
            return Some(rtt);
        }

        let (weighted_sum, bitrate_sum) = self
            .peers
            .iter()
            .filter_map(|peer| match peer.rtt {
                Some(rtt) if peer.weight() > 0 && rtt.is_finite() && rtt >= 0.0 => {
                    Some((rtt, peer.weight()))
                }
                _ => None,
            })
            .fold(
                (0.0, 0u64),
                |(weighted_sum, bitrate_sum), (rtt, bitrate)| {
                    (
                        weighted_sum + rtt * bitrate as f64,
                        bitrate_sum + bitrate as u64,
                    )
                },
            );

        if bitrate_sum == 0 {
            return None;
        }

        Some(weighted_sum / bitrate_sum as f64)
    }

    fn rtt_message(&self) -> String {
        match self.rtt() {
            Some(rtt) => format!(", {} ms", rtt.round()),
            None => String::new(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenIRL {
    /// URL to the OpenIRL stats page (ex; http://127.0.0.1:8080/stats/play_38f01143fc4049c5836d7f7dcaf1a31f )
    pub stats_url: String,

    /// Client to make HTTP requests with
    #[serde(skip, default = "default_reqwest_client")]
    pub client: reqwest::Client,
}

impl OpenIRL {
    pub async fn get_stats(&self) -> Option<Stat> {
        let res = match self.client.get(&self.stats_url).send().await {
            Ok(res) => res,
            Err(e) => {
                error!("Stats page is unreachable, {}", e);
                return None;
            }
        };

        if res.status() != reqwest::StatusCode::OK {
            error!("Error accessing stats page ({})", self.stats_url);
            return None;
        }

        let text = res.text().await.ok()?;
        let data: Value = serde_json::from_str(&text).ok()?;

        // Check if "publisher" field exists - if not, stream is offline
        let publisher = match data.get("publisher") {
            Some(publisher) => publisher,
            None => {
                // Publisher is offline - return None (standard pattern)
                return None;
            }
        };

        let stream: Stat = match serde_json::from_value(publisher.to_owned()) {
            Ok(stats) => stats,
            Err(error) => {
                trace!("{}", &data);
                error!("Error parsing stats ({}) {}", self.stats_url, error);
                return None;
            }
        };

        trace!("{:#?}", stream);
        Some(stream)
    }
}

#[async_trait]
#[typetag::serde]
impl SwitchLogic for OpenIRL {
    /// Which scene to switch to
    async fn switch(&self, triggers: &Triggers) -> SwitchType {
        let stats = match self.get_stats().await {
            Some(b) => b,
            None => return SwitchType::Offline,
        };

        if let Some(offline) = triggers.offline
            && stats.bitrate > 0
            && stats.bitrate <= offline
        {
            return SwitchType::Offline;
        }

        let rtt = stats.rtt();

        if let Some(rtt_offline) = triggers.rtt_offline
            && let Some(rtt) = rtt
            && rtt >= rtt_offline.into()
        {
            return SwitchType::Offline;
        }

        if stats.bitrate == 0 {
            return SwitchType::Offline;
        }

        if stats.bitrate == 1 {
            return SwitchType::Previous;
        }

        if let Some(low) = triggers.low
            && stats.bitrate <= low
        {
            return SwitchType::Low;
        }

        if let Some(rtt_trigger) = triggers.rtt
            && let Some(rtt) = rtt
            && rtt >= rtt_trigger.into()
        {
            return SwitchType::Low;
        }

        return SwitchType::Normal;
    }
}

#[async_trait]
#[typetag::serde]
impl StreamServersCommands for OpenIRL {
    async fn bitrate(&self) -> super::Bitrate {
        let stats = match self.get_stats().await {
            Some(stats) => stats,
            None => return super::Bitrate { message: None },
        };

        let message = format!("{} Kbps{}", stats.bitrate, stats.rtt_message());
        super::Bitrate {
            message: Some(message),
        }
    }

    async fn source_info(&self) -> Option<String> {
        let stats = self.get_stats().await?;

        let mut bitrate = format!("{} Kbps{}", stats.bitrate, stats.rtt_message());
        if let Some(latency) = stats.latency {
            bitrate.push_str(&format!(" at {} ms latency", latency));
        }
        let dropped = format!("dropped {} packets", stats.dropped_pkts);

        Some(format!("{} | {}", bitrate, dropped))
    }
}

#[typetag::serde]
impl Bsl for OpenIRL {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_connection_rtt() {
        let stat: Stat = serde_json::from_str(
            r#"{"bitrate":3000,"buffer":335,"dropped_pkts":0,"latency":3000,"rtt":42.4,"uptime":1}"#,
        )
        .unwrap();

        assert_eq!(stat.rtt(), Some(42.4));
    }

    #[test]
    fn parses_rtmp_ingest_without_latency() {
        let stat: Stat = serde_json::from_str(
            r#"{"bitrate":6808,"buffer":0,"dropped_pkts":0,"rtt":26.458,"throughput":7001,"uptime":116}"#,
        )
        .unwrap();

        assert_eq!(stat.latency, None);
        assert_eq!(stat.rtt(), Some(26.458));
    }

    #[test]
    fn weights_bonded_peer_rtt_by_bitrate() {
        let stat: Stat = serde_json::from_str(
            r#"{"bitrate":3,"buffer":335,"dropped_pkts":0,"latency":3000,"peers":[{"bitrate":479,"connection_id":"4d2fc15b","jitter":12.069,"rtt":20.501,"throughput":483,"uptime":1},{"bitrate":284,"connection_id":"bf51f69f","jitter":12.165,"rtt":84.249,"throughput":288,"uptime":0}],"quality":100.0,"throughput":771,"uptime":1}"#,
        )
        .unwrap();

        let expected = (20.501 * 479.0 + 84.249 * 284.0) / 763.0;
        assert!((stat.rtt().unwrap() - expected).abs() < 0.000_001);
    }

    #[test]
    fn ignores_inactive_peers() {
        let stat: Stat = serde_json::from_str(
            r#"{"bitrate":500,"buffer":335,"dropped_pkts":0,"latency":3000,"peers":[{"bitrate":500,"rtt":60.0},{"bitrate":0,"rtt":5.0}],"uptime":1}"#,
        )
        .unwrap();

        assert_eq!(stat.rtt(), Some(60.0));
    }

    #[test]
    fn no_active_peers_is_none() {
        let stat: Stat = serde_json::from_str(
            r#"{"bitrate":0,"buffer":335,"dropped_pkts":0,"latency":3000,"peers":[{"bitrate":0,"rtt":20.0}],"uptime":1}"#,
        )
        .unwrap();

        assert_eq!(stat.rtt(), None);
    }

    #[test]
    fn missing_rtt_without_peers_is_none() {
        let stat: Stat = serde_json::from_str(
            r#"{"bitrate":3000,"buffer":335,"dropped_pkts":0,"latency":3000,"uptime":1}"#,
        )
        .unwrap();

        assert_eq!(stat.rtt(), None);
    }

    #[test]
    fn parses_peers_without_rtt() {
        // srtla-receiver 1.2.0: top-level rtt present, peers report no rtt
        let stat: Stat = serde_json::from_str(
            r#"{"bitrate":10154,"buffer":2986,"dropped_pkts":0,"latency":3000,"peers":[{"bitrate":9218,"connection_id":"b505e7af","jitter":15.302,"throughput":9485,"uptime":105},{"bitrate":936,"connection_id":"d8cca13b","jitter":30.402,"throughput":949,"uptime":105}],"rtt":66.867,"throughput":10434,"uptime":106}"#,
        )
        .unwrap();

        assert_eq!(stat.rtt(), Some(66.867));
    }

    #[test]
    fn skips_peers_without_rtt_in_weighted_average() {
        let stat: Stat = serde_json::from_str(
            r#"{"bitrate":800,"buffer":335,"dropped_pkts":0,"latency":3000,"peers":[{"bitrate":500,"rtt":40.0},{"bitrate":300}],"uptime":1}"#,
        )
        .unwrap();

        assert_eq!(stat.rtt(), Some(40.0));
    }

    #[test]
    fn peers_without_rtt_and_no_top_level_rtt_is_none() {
        let stat: Stat = serde_json::from_str(
            r#"{"bitrate":800,"buffer":335,"dropped_pkts":0,"latency":3000,"peers":[{"bitrate":800}],"uptime":1}"#,
        )
        .unwrap();

        assert_eq!(stat.rtt(), None);
    }

    #[test]
    fn parses_rist_peers_weighted_by_throughput() {
        // RIST: peers report throughput but no bitrate, no top-level rtt
        let stat: Stat = serde_json::from_str(
            r#"{"bitrate":1417,"buffer":1210,"dropped_pkts":0,"jitter":2.018,"peers":[{"connection_id":"2a3c902e","rtt":37.0,"throughput":1053,"uptime":215},{"connection_id":"11bceb64","rtt":41.0,"throughput":1518,"uptime":215}],"quality":68.13,"throughput":1637,"uptime":216}"#,
        )
        .unwrap();

        let expected = (37.0 * 1053.0 + 41.0 * 1518.0) / 2571.0;
        assert!((stat.rtt().unwrap() - expected).abs() < 0.000_001);
    }
}
