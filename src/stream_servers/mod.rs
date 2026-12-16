use std::{any::Any, env};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::switcher;

pub mod belabox;
pub mod goirl;
pub mod irlhosting;
pub mod mediamtx;
pub mod nginx;
pub mod nimble;
pub mod nms;
// pub mod obs;
pub mod openirl;
pub mod openrtmp;
pub mod rist;
pub mod sls;
pub mod sls_srtla;
pub mod websocket;
pub mod xiu;

pub use belabox::Belabox;
pub use goirl::GoIrl;
pub use irlhosting::Irlhosting;
pub use mediamtx::Mediamtx;
pub use nginx::Nginx;
pub use nimble::Nimble;
pub use nms::NodeMediaServer;
// pub use obs::Obs;
pub use openirl::OpenIRL;
pub use openrtmp::OpenRTMP;
pub use rist::Rist;
pub use sls::SrtLiveServer;
pub use sls_srtla::SlsSrtla;
pub use websocket::WebSocketStats;
pub use xiu::Xiu;

#[async_trait]
#[typetag::serde(tag = "type")]
pub trait SwitchLogic {
    /// Which scene to switch to
    async fn switch(&self, triggers: &switcher::Triggers) -> switcher::SwitchType;
}

/// Chat commands
#[async_trait]
#[typetag::serde(tag = "type")]
pub trait StreamServersCommands {
    async fn bitrate(&self) -> Bitrate;
    async fn source_info(&self) -> Option<String>;
}

#[typetag::serde(tag = "type")]
pub trait Bsl: SwitchLogic + StreamServersCommands + Send + Sync {
    fn as_any_mut(&mut self) -> &mut dyn Any;

    fn instant_degrade(&self) -> bool {
        false
    }

    fn delay_normal_recovery(&self) -> bool {
        false
    }

    /// Whether Previous means an initial measurement is still pending.
    /// Other providers retain the normal previous-scene behavior.
    fn previous_is_pending(&self) -> bool {
        false
    }
}

#[derive(Debug)]
pub struct Bitrate {
    pub message: Option<String>,
}

// TODO: This needs a better name
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamServer {
    /// The stream server
    pub stream_server: Box<dyn Bsl>,

    /// A name to differentiate in case of multiple stream servers
    pub name: String,

    /// Priority
    pub priority: Option<i32>,

    /// Override default scenes
    pub override_scenes: Option<switcher::SwitchingScenes>,

    pub depends_on: Option<DependsOn>,

    /// Stream server enabled
    #[serde(default = "default_server_enabled")]
    pub enabled: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DependsOn {
    pub name: String,
    pub backup_scenes: switcher::SwitchingScenes,
}

fn default_server_enabled() -> bool {
    true
}

static APP_USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"),);

fn default_reqwest_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(APP_USER_AGENT)
        .danger_accept_invalid_certs(env::var("ACCEPT_INVALID_CERTS").is_ok())
        .build()
        .expect("Failed to create reqwest client")
}
