use hearthd_config::FromConfig;

/// Configuration for one kiosk.
#[derive(Debug, Clone, FromConfig)]
pub struct Config {
    /// Path to the JSON template the kiosk draws its dashboard from.
    pub template: String,
}
