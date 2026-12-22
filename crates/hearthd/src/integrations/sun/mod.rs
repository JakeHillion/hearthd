mod config;
mod position;
// Private module - allowed by clippy.toml allow-private-module-inception
#[allow(clippy::module_inception)]
mod sun;

use anyhow::Context;
pub use config::Config as SunConfig;
use linkme::distributed_slice;
pub use sun::SunIntegration;

use crate::engine;

/// A configured location's name and coordinates.
#[derive(Debug, Clone)]
pub struct Site {
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
}

#[distributed_slice(engine::INTEGRATION_REGISTRY)]
fn init_sun(ctx: &engine::IntegrationContext) -> engine::IntegrationFactoryResult {
    let sun_config = match &ctx.config.integrations.sun {
        Some(c) if !c.locations.is_empty() => c,
        _ => return Ok(None),
    };

    let mut sites = Vec::with_capacity(sun_config.locations.len());
    for name in &sun_config.locations {
        let location = ctx
            .config
            .locations
            .locations
            .get(name)
            .with_context(|| format!("sun: location '{name}' is not defined in [locations]"))?;
        sites.push(Site {
            name: name.clone(),
            latitude: location.latitude,
            longitude: location.longitude,
        });
    }

    Ok(Some(Box::new(SunIntegration::new(sites))))
}
