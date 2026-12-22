use std::error::Error;
use std::time::Duration;
use std::time::SystemTime;

use async_trait::async_trait;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tracing::info;
use tracing::warn;

use super::Site;
use super::position::position;
use crate::engine::Integration;
use crate::engine::IntegrationSender;
use crate::engine::StreamClosed;
use crate::engine::ToIntegrationMessage;
use crate::matter::Cluster;
use crate::matter::Endpoint;
use crate::matter::EndpointId;
use crate::matter::LocalKey;
use crate::matter::Node;

const INTEGRATION_NAME: &str = "sun";

const SUN_ENDPOINT: EndpointId = 1;

/// How often the position is worked out. The sun crosses a quarter of a
/// degree of sky in this long, half its own width.
const UPDATE_INTERVAL: Duration = Duration::from_secs(60);

/// Publishes a node per configured location, carrying where the sun is seen
/// from there.
pub struct SunIntegration {
    sites: Vec<Site>,
    _task: Option<JoinHandle<()>>,
}

impl SunIntegration {
    pub fn new(sites: Vec<Site>) -> Self {
        Self { sites, _task: None }
    }

    /// The location alone would share its name with that location's weather.
    fn build_node(site: &Site) -> Node {
        Node {
            key: LocalKey::from(site.name.as_str()),
            name: Some(format!("{} sun", site.name)),
            endpoints: [(SUN_ENDPOINT, Endpoint::from_clusters([Self::cluster(site)]))].into(),
        }
    }

    fn cluster(site: &Site) -> Cluster {
        Cluster::SunPosition(position(site.latitude, site.longitude, SystemTime::now()))
    }

    async fn run(sites: Vec<Site>, to_engine: IntegrationSender) -> Result<(), StreamClosed> {
        let mut interval = tokio::time::interval(UPDATE_INTERVAL);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // The first tick is immediate, and the nodes were just announced with
        // the position they had then.
        interval.tick().await;
        loop {
            interval.tick().await;
            for site in &sites {
                let key = LocalKey::from(site.name.as_str());
                to_engine
                    .report(&key, SUN_ENDPOINT, Self::cluster(site))
                    .await?;
            }
        }
    }
}

#[async_trait]
impl Integration for SunIntegration {
    fn name(&self) -> &str {
        INTEGRATION_NAME
    }

    async fn setup(&mut self, tx: IntegrationSender) -> Result<(), Box<dyn Error + Send>> {
        for site in &self.sites {
            tx.node_added(Self::build_node(site))
                .await
                .map_err(|e| -> Box<dyn Error + Send> { Box::new(e) })?;
        }
        let sites = std::mem::take(&mut self.sites);
        self._task = Some(tokio::spawn(async move {
            if let Err(e) = Self::run(sites, tx).await {
                warn!("sun: stopped reporting: {e}");
            }
        }));
        info!("sun integration setup complete");
        Ok(())
    }

    async fn handle_message(
        &mut self,
        msg: ToIntegrationMessage,
    ) -> Result<(), Box<dyn Error + Send>> {
        match msg {
            ToIntegrationMessage::InvokeCommand { key, .. }
            | ToIntegrationMessage::WriteAttribute { key, .. } => {
                Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("the sun at {key} is read-only"),
                )))
            }
        }
    }

    async fn shutdown(&mut self) -> Result<(), Box<dyn Error + Send>> {
        info!("sun integration shutting down");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Event;
    use crate::engine::NodeId;

    #[tokio::test(start_paused = true)]
    async fn each_location_has_a_node_that_is_kept_up_to_date() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut integration = SunIntegration::new(vec![Site {
            name: "home".to_string(),
            latitude: 59.9139,
            longitude: 10.7522,
        }]);
        integration
            .setup(IntegrationSender::new(INTEGRATION_NAME, tx))
            .await
            .unwrap();
        let id = NodeId::derive(INTEGRATION_NAME, &LocalKey::from("home"));

        let Event::NodeAdded { node_id, node } = rx.recv().await.unwrap().event else {
            panic!("the node is announced first");
        };
        assert_eq!(node_id, id);
        assert_eq!(node.name.as_deref(), Some("home sun"));
        assert!(
            node.endpoints[&SUN_ENDPOINT]
                .clusters
                .contains_key("SunPosition")
        );

        let announced = tokio::time::Instant::now();
        for minutes in 1..=2 {
            let Event::Report {
                node_id, cluster, ..
            } = rx.recv().await.unwrap().event
            else {
                panic!("only reports follow");
            };
            assert_eq!(node_id, id);
            assert!(matches!(cluster, Cluster::SunPosition(_)));
            assert_eq!(announced.elapsed().as_secs(), minutes * 60);
        }
    }
}
