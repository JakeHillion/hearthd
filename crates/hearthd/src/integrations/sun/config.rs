use hearthd_config::FromConfig;

/// Configuration for the sun integration.
#[derive(Debug, Clone, FromConfig)]
pub struct Config {
    /// Names of `[locations]` entries to publish the sun's position for.
    ///
    /// Empty disables the integration.
    pub locations: Vec<String>,
}
