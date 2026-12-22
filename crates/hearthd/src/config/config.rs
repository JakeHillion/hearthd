use std::collections::HashMap;
use std::path::PathBuf;

use hearthd_config::ConfigValue;
use hearthd_config::Diagnostic;
use hearthd_config::Diagnostics;
use hearthd_config::FromConfig;
use hearthd_config::Validate;
use hearthd_config::Validation;
use serde::Deserialize;
use tracing_subscriber::filter::LevelFilter;

#[derive(Debug, FromConfig)]
pub struct Config {
    pub logging: LoggingConfig,
    pub locations: LocationsConfig,
    pub http: HttpConfig,
    pub integrations: IntegrationsConfig,
    pub automations: AutomationsConfig,
    pub aliases: AliasesConfig,
    pub kiosks: HashMap<String, crate::kiosks::Config>,
    #[cfg(feature = "voice")]
    pub voice: Option<crate::voice::Config>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, ConfigValue)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Trace,
    Debug,
    #[default]
    Info,
    Warn,
    Error,
}

impl From<LogLevel> for LevelFilter {
    fn from(level: LogLevel) -> Self {
        match level {
            LogLevel::Trace => LevelFilter::TRACE,
            LogLevel::Debug => LevelFilter::DEBUG,
            LogLevel::Info => LevelFilter::INFO,
            LogLevel::Warn => LevelFilter::WARN,
            LogLevel::Error => LevelFilter::ERROR,
        }
    }
}

#[derive(Debug, Default, FromConfig)]
pub struct LoggingConfig {
    /// Log level: trace, debug, info, warn, error
    #[config(default = LogLevel::default())]
    pub level: LogLevel,

    pub overrides: HashMap<String, LogLevel>,
}

#[derive(Debug, Default, FromConfig)]
pub struct LocationsConfig {
    /// The default location to use
    pub default: Option<String>,

    /// Named locations with their configurations
    #[config(flatten)]
    pub locations: HashMap<String, Location>,
}

#[derive(Debug, Clone, Default, FromConfig)]
#[allow(dead_code)] // Fields are used by application code, not in tests
pub struct Location {
    /// Latitude in decimal degrees
    pub latitude: f64,

    /// Longitude in decimal degrees
    pub longitude: f64,

    /// Elevation in meters (optional, can be inferred)
    pub elevation_m: Option<f64>,

    /// Timezone identifier (optional, can be inferred from lat/long)
    pub timezone: Option<String>,
}

#[derive(Debug, Clone, FromConfig)]
pub struct HttpConfig {
    /// Listen address for the HTTP API server
    #[config(default = "127.0.0.1")]
    pub listen: String,

    /// Port for the HTTP API server
    #[config(default = 8565)]
    pub port: u16,
}

#[derive(Debug, Default, FromConfig)]
pub struct IntegrationsConfig {
    #[cfg(feature = "integration_anker_solix")]
    pub anker_solix: Option<crate::integrations::anker_solix::Config>,

    #[cfg(feature = "integration_mqtt")]
    pub mqtt: Option<crate::integrations::mqtt::MqttConfig>,

    #[cfg(feature = "integration_ecoflow")]
    pub ecoflow: Option<crate::integrations::ecoflow::EcoFlowConfig>,

    #[cfg(feature = "integration_metno")]
    pub metno: Option<crate::integrations::metno::MetnoConfig>,

    #[cfg(feature = "integration_snapcast")]
    pub snapcast: Option<crate::integrations::snapcast::SnapcastConfig>,

    #[cfg(feature = "integration_sun")]
    pub sun: Option<crate::integrations::sun::SunConfig>,

    #[cfg(feature = "integration_apc")]
    pub apc: Option<crate::integrations::apc::ApcConfig>,

    #[cfg(feature = "integration_wake_on_lan")]
    pub wake_on_lan: Option<crate::integrations::wake_on_lan::WolConfig>,
}

#[derive(Debug, Default, FromConfig)]
pub struct AutomationsConfig {
    /// Named automations (key is name, value contains file path)
    #[config(flatten)]
    pub automations: HashMap<String, AutomationEntry>,
}

#[derive(Debug, Clone, FromConfig)]
pub struct AutomationEntry {
    /// Path to the .hda file
    pub file: String,
}

/// Extra names for nodes. Each alias names an integration and that
/// integration's own key for the node, which is what the node's id is
/// derived from, so an alias resolves before its node has appeared and
/// survives the node being renamed upstream.
#[derive(Debug, Default, FromConfig)]
pub struct AliasesConfig {
    #[config(flatten)]
    pub aliases: HashMap<String, AliasTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq, FromConfig)]
pub struct AliasTarget {
    /// Name of the integration that owns the node.
    pub integration: String,
    /// The integration's own key for the node, as `/v1/state` shows it.
    pub key: String,
}

/// Whether `name` can stand as an identifier: `[a-z_][a-z0-9_]*`. Aliases
/// are the names automations will address nodes by, so they are held to
/// the same syntax now rather than becoming unaddressable later.
fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

impl Config {
    /// Load configuration from multiple TOML files with import resolution
    pub fn from_files(paths: &[PathBuf]) -> Result<(Self, Diagnostics), Diagnostics> {
        let (config, diagnostics) = hearthd_config::load::<Config>(paths);

        match config {
            Some(config) if !diagnostics.0.iter().any(Diagnostic::is_error) => {
                Ok((config, diagnostics))
            }
            _ => Err(diagnostics),
        }
    }
}

impl Validate for Config {
    fn validate(&self, validation: &mut Validation<'_>) {
        if self.kiosks.contains_key("template") {
            validation.field("kiosks").key("template").error(
                "a kiosk cannot be named 'template': /v1/kiosks/template is where templates are served",
            );
        }
    }
}

impl Validate for LocationsConfig {
    fn validate(&self, validation: &mut Validation<'_>) {
        if let Some(default) = &self.default {
            if !self.locations.contains_key(default) {
                validation.field("default").error(format!(
                    "default location '{default}' not found in locations"
                ));
            }
        }
    }
}

impl Validate for AliasesConfig {
    fn validate(&self, validation: &mut Validation<'_>) {
        for name in self.aliases.keys() {
            if !is_identifier(name) {
                validation.key(name).error(format!(
                    "alias '{name}' must be an identifier: lowercase letters, digits and underscores, not starting with a digit"
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;

    use super::*;

    fn load_single(name: &str, contents: &str) -> Result<(Config, Diagnostics), Diagnostics> {
        let dir = std::env::temp_dir().join(format!("hearthd_test_{name}"));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        fs::write(&path, contents).unwrap();
        let result = Config::from_files(&[path]);
        fs::remove_dir_all(&dir).ok();
        result
    }

    /// What is reported for a config that does not load, without colour and
    /// with the temporary directory left off the file name.
    fn load_errors(name: &str, contents: &str) -> String {
        let dir = std::env::temp_dir().join(format!("hearthd_test_{name}"));
        let diagnostics = load_single(name, contents).unwrap_err();
        hearthd_config::format_diagnostics_plain(&diagnostics.0)
            .replace(&format!("{}/", dir.display()), "")
    }

    #[test]
    fn aliases_name_an_integration_and_its_key() {
        let (config, diagnostics) = load_single(
            "aliases_parse",
            r#"
[aliases]
lamp = { integration = "mqtt", key = "light/0x00158d0001abcd12" }
desktop = { integration = "wake_on_lan", key = "desktop" }
"#,
        )
        .unwrap();

        assert!(diagnostics.0.is_empty());
        assert_eq!(config.aliases.aliases.len(), 2);
        assert_eq!(
            config.aliases.aliases["lamp"],
            AliasTarget {
                integration: "mqtt".to_string(),
                key: "light/0x00158d0001abcd12".to_string(),
            }
        );
    }

    #[test]
    fn an_alias_that_is_not_an_identifier_is_rejected() {
        for bad in ["Living Room", "1st_lamp", "lamp-1"] {
            let result = load_single(
                "aliases_reject",
                &format!(
                    "[aliases]
\"{bad}\" = {{ integration = \"mqtt\", key = \"x\" }}
"
                ),
            );
            let err = result.expect_err("config should be rejected").to_string();
            assert!(err.contains(&format!("aliases.{bad}")), "{err}");
        }
    }

    #[test]
    fn a_kiosk_cannot_be_named_template() {
        let errors = load_errors(
            "kiosk_name",
            "[kiosks.template]\ntemplate = \"hall.json\"\n",
        );
        assert!(
            errors.contains("a kiosk cannot be named 'template'"),
            "{errors}"
        );
    }

    #[test]
    fn a_section_can_set_one_field_and_default_the_rest() {
        let (config, diagnostics) = load_single(
            "partial_sections",
            r#"
[http]
port = 9000

[logging.overrides]
"hearthd::api" = "debug"
"#,
        )
        .unwrap();

        assert!(diagnostics.0.is_empty());
        assert_eq!(config.http.listen, "127.0.0.1");
        assert_eq!(config.http.port, 9000);
        assert_eq!(config.logging.level, LogLevel::Info);
        assert_eq!(config.logging.overrides["hearthd::api"], LogLevel::Debug);
    }

    #[test]
    fn cross_field_problems_point_at_what_is_wrong() {
        let errors = load_errors(
            "cross_field",
            r#"
[locations]
default = "work"

[locations.home]
latitude = 59.9139
longitude = 10.7522

[aliases]
"Living Room" = { integration = "mqtt", key = "light/1" }
"#,
        );

        insta::assert_snapshot!(errors, @r#"
        Error: Validation error in 'locations.default'
           ╭─[ config.toml:3:11 ]
           │
         3 │ default = "work"
           │           ───┬──  
           │              ╰──── default location 'work' not found in locations
        ───╯
        Error: Validation error in 'aliases.Living Room'
            ╭─[ config.toml:10:1 ]
            │
         10 │ "Living Room" = { integration = "mqtt", key = "light/1" }
            │ ──────┬──────  
            │       ╰──────── alias 'Living Room' must be an identifier: lowercase letters, digits and underscores, not starting with a digit
        ────╯
        "#);
    }

    #[test]
    fn a_misspelt_key_is_warned_about_but_still_loads() {
        let dir = std::env::temp_dir().join("hearthd_test_misspelt");
        let (config, diagnostics) = load_single(
            "misspelt",
            r#"
[http]
prot = 9000

[integrations.wake_on_lan.hosts.lab_server]
host = "192.168.1.50"
mac = "AA:BB:CC:DD:EE:FF"
ping_interval = 5000
"#,
        )
        .unwrap();

        assert_eq!(config.http.port, 8565);
        let warnings = hearthd_config::format_diagnostics_plain(&diagnostics.0)
            .replace(&format!("{}/", dir.display()), "");
        insta::assert_snapshot!(warnings, @"
        Warning: Unknown key 'http.prot'
           ╭─[ config.toml:3:1 ]
           │
         3 │ prot = 9000
           │ ──┬─  
           │   ╰─── nothing reads this key
        ───╯
        Warning: Unknown key 'integrations.wake_on_lan.hosts.lab_server.ping_interval'
           ╭─[ config.toml:8:1 ]
           │
         8 │ ping_interval = 5000
           │ ──────┬──────  
           │       ╰──────── nothing reads this key
        ───╯
        ");
    }

    #[test]
    fn a_log_override_may_share_a_name_with_a_field() {
        let (config, diagnostics) = load_single(
            "override_level",
            r#"
[logging]
level = "info"

[logging.overrides]
level = "debug"
"#,
        )
        .unwrap();

        assert!(diagnostics.0.is_empty());
        assert_eq!(config.logging.level, LogLevel::Info);
        assert_eq!(config.logging.overrides["level"], LogLevel::Debug);
    }

    #[test]
    fn automations_name_their_files() {
        let (config, diagnostics) = load_single(
            "automations",
            r#"
[automations.lights]
file = "lights.hda"

[automations.heating]
file = "heating.hda"
"#,
        )
        .unwrap();

        assert!(diagnostics.0.is_empty());
        let automations = &config.automations.automations;
        assert_eq!(automations.len(), 2);
        assert_eq!(automations["lights"].file, "lights.hda");
        assert_eq!(automations["heating"].file, "heating.hda");
    }

    #[test]
    fn every_wrong_type_in_a_table_is_reported() {
        let err = load_single(
            "two_types",
            r#"
[http]
listen = 1
port = "8565"

[locations.home]
latitude = "north"
elevation_m = "high"
"#,
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains("'http.listen'"), "{err}");
        assert!(err.contains("'http.port'"), "{err}");
        assert!(err.contains("'locations.home.latitude'"), "{err}");
        assert!(err.contains("'locations.home.elevation_m'"), "{err}");
        assert!(err.contains("'locations.home.longitude'"), "{err}");
    }

    #[test]
    fn mistakes_in_separate_sections_are_all_reported() {
        let err = load_single(
            "two_sections",
            r#"
[http]
port = "8565"

[logging]
level = "loud"
"#,
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains("expected u16"), "{err}");
        assert!(err.contains("unknown variant `loud`"), "{err}");
    }

    // All tests now use Config::from_files() with actual file I/O
    // This ensures we test the real loading path

    #[test]
    fn test_merge_non_overlapping_configs() {
        let temp_dir = std::env::temp_dir().join("hearthd_test_merge");
        fs::create_dir_all(&temp_dir).unwrap();

        let base_path = temp_dir.join("base.toml");
        let mut base_file = fs::File::create(&base_path).unwrap();
        write!(
            base_file,
            r#"
[logging]
level = "info"

[locations.home]
latitude = 59.9139
longitude = 10.7522
"#
        )
        .unwrap();

        let extra_path = temp_dir.join("extra.toml");
        let mut extra_file = fs::File::create(&extra_path).unwrap();
        write!(
            extra_file,
            r#"
[logging.overrides]
"hearthd::api" = "debug"

[locations.work]
latitude = 60.0
longitude = 11.0
"#
        )
        .unwrap();

        let result = Config::from_files(&[base_path.clone(), extra_path.clone()]);
        assert!(result.is_ok(), "Config loading failed: {:?}", result.err());

        let (config, diagnostics) = result.unwrap();
        assert_eq!(diagnostics.0.len(), 0, "Expected no diagnostics");
        assert_eq!(config.logging.level, LogLevel::Info);
        assert_eq!(config.logging.overrides.len(), 1);
        assert_eq!(
            config.logging.overrides.get("hearthd::api"),
            Some(&LogLevel::Debug)
        );
        assert_eq!(config.locations.locations.len(), 2);
        assert!(config.locations.locations.contains_key("home"));
        assert!(config.locations.locations.contains_key("work"));

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_conflict_detection() {
        let temp_dir = std::env::temp_dir().join("hearthd_test_conflict");
        fs::create_dir_all(&temp_dir).unwrap();

        let base_path = temp_dir.join("base.toml");
        let mut base_file = fs::File::create(&base_path).unwrap();
        write!(
            base_file,
            r#"
[logging]
level = "info"
"#
        )
        .unwrap();

        let conflict_path = temp_dir.join("conflict.toml");
        let mut conflict_file = fs::File::create(&conflict_path).unwrap();
        write!(
            conflict_file,
            r#"
[logging]
level = "debug"
"#
        )
        .unwrap();

        let result = Config::from_files(&[base_path.clone(), conflict_path.clone()]);
        assert!(result.is_err());

        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("logging.level"));

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_import_resolution() {
        let temp_dir = std::env::temp_dir().join("hearthd_test_imports");
        fs::create_dir_all(&temp_dir).unwrap();

        let base_path = temp_dir.join("base.toml");
        let mut base_file = fs::File::create(&base_path).unwrap();
        write!(
            base_file,
            r#"
[logging]
level = "info"
"#
        )
        .unwrap();

        let main_path = temp_dir.join("main.toml");
        let mut main_file = fs::File::create(&main_path).unwrap();
        write!(
            main_file,
            r#"
imports = ["base.toml"]

[locations.home]
latitude = 59.9139
longitude = 10.7522
"#
        )
        .unwrap();

        let result = Config::from_files(std::slice::from_ref(&main_path));
        assert!(result.is_ok());

        let (config, _diagnostics) = result.unwrap();
        assert_eq!(config.logging.level, LogLevel::Info);
        assert_eq!(config.locations.locations.len(), 1);

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_import_cycle_detection() {
        let temp_dir = std::env::temp_dir().join("hearthd_test_cycle");
        fs::create_dir_all(&temp_dir).unwrap();

        let a_path = temp_dir.join("a.toml");
        let mut a_file = fs::File::create(&a_path).unwrap();
        write!(
            a_file,
            r#"
imports = ["b.toml"]

[logging]
level = "info"
"#
        )
        .unwrap();

        let b_path = temp_dir.join("b.toml");
        let mut b_file = fs::File::create(&b_path).unwrap();
        write!(
            b_file,
            r#"
imports = ["a.toml"]

[locations]
"#
        )
        .unwrap();

        let result = Config::from_files(std::slice::from_ref(&a_path));
        assert!(result.is_err());

        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("cycle") || err_msg.contains("Import"));

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_multiple_conflicts_reported() {
        let temp_dir = std::env::temp_dir().join("hearthd_test_multi_conflict");
        fs::create_dir_all(&temp_dir).unwrap();

        let base_path = temp_dir.join("base.toml");
        let mut base_file = fs::File::create(&base_path).unwrap();
        write!(
            base_file,
            r#"
[logging]
level = "info"

[logging.overrides]
"target1" = "trace"

[locations]
default = "home"
"#
        )
        .unwrap();

        let conflict_path = temp_dir.join("conflict.toml");
        let mut conflict_file = fs::File::create(&conflict_path).unwrap();
        write!(
            conflict_file,
            r#"
[logging]
level = "debug"

[logging.overrides]
"target1" = "error"

[locations]
default = "work"
"#
        )
        .unwrap();

        let result = Config::from_files(&[base_path.clone(), conflict_path.clone()]);
        assert!(result.is_err());

        let err_msg = result.unwrap_err().to_string();
        // Should report all 3 conflicts
        assert!(err_msg.contains("logging.level"));
        assert!(err_msg.contains("logging.overrides.target1"));
        assert!(err_msg.contains("locations.default"));

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_relative_import_paths() {
        let temp_dir = std::env::temp_dir().join("hearthd_test_relative");
        let subdir = temp_dir.join("configs");
        fs::create_dir_all(&subdir).unwrap();

        let base_path = subdir.join("base.toml");
        let mut base_file = fs::File::create(&base_path).unwrap();
        write!(
            base_file,
            r#"
[logging]
level = "info"
"#
        )
        .unwrap();

        let main_path = temp_dir.join("main.toml");
        let mut main_file = fs::File::create(&main_path).unwrap();
        write!(
            main_file,
            r#"
imports = ["configs/base.toml"]

[locations.home]
latitude = 59.9139
longitude = 10.7522
"#
        )
        .unwrap();

        let result = Config::from_files(std::slice::from_ref(&main_path));
        assert!(result.is_ok());

        let (config, _diagnostics) = result.unwrap();
        assert_eq!(config.logging.level, LogLevel::Info);

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_empty_config_file() {
        let temp_dir = std::env::temp_dir().join("hearthd_test_empty");
        fs::create_dir_all(&temp_dir).unwrap();

        let empty_path = temp_dir.join("empty.toml");
        let _empty_file = fs::File::create(&empty_path).unwrap();
        // File is completely empty

        let result = Config::from_files(std::slice::from_ref(&empty_path));

        // Empty file should parse successfully but emit warning
        assert!(result.is_ok(), "Empty config should parse successfully");

        let (config, diagnostics) = result.unwrap();
        assert_eq!(
            diagnostics.0.len(),
            1,
            "Expected 1 warning for empty config"
        );
        assert!(diagnostics.0[0].is_warning(), "Expected a warning");

        assert_eq!(config.logging.level, LogLevel::Info); // Default
        assert_eq!(config.locations.locations.len(), 0);

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_minimal_location_only_config() {
        let temp_dir = std::env::temp_dir().join("hearthd_test_minimal");
        fs::create_dir_all(&temp_dir).unwrap();

        let minimal_path = temp_dir.join("minimal.toml");
        let mut minimal_file = fs::File::create(&minimal_path).unwrap();
        write!(
            minimal_file,
            "[locations.home]\nlatitude = 59.9139\nlongitude = 10.7522"
        )
        .unwrap();

        let result = Config::from_files(std::slice::from_ref(&minimal_path));
        assert!(
            result.is_ok(),
            "Minimal config should parse successfully: {:?}",
            result.err()
        );

        let (config, diagnostics) = result.unwrap();
        assert_eq!(
            diagnostics.0.len(),
            0,
            "Expected no diagnostics for valid config"
        );

        // Logging should use defaults
        assert_eq!(config.logging.level, LogLevel::Info);
        assert_eq!(config.logging.overrides.len(), 0);

        // Location should be present
        assert_eq!(config.locations.locations.len(), 1);
        assert!(config.locations.locations.contains_key("home"));

        let home = config.locations.locations.get("home").unwrap();
        assert_eq!(home.latitude, 59.9139);
        assert_eq!(home.longitude, 10.7522);
        assert_eq!(home.elevation_m, None);
        assert_eq!(home.timezone, None);

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_missing_file_error() {
        let missing_path = PathBuf::from("/nonexistent/config.toml");

        let result = Config::from_files(std::slice::from_ref(&missing_path));
        assert!(result.is_err(), "Should fail when file doesn't exist");

        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("Failed to read"),
            "Error should mention read failure"
        );
        assert!(
            err_msg.contains("/nonexistent/config.toml"),
            "Error should include file path"
        );
    }

    #[test]
    fn test_validation_error_missing_latitude() {
        let temp_dir = std::env::temp_dir().join("hearthd_test_missing_latitude");
        fs::create_dir_all(&temp_dir).unwrap();

        let config_path = temp_dir.join("config.toml");
        let mut config_file = fs::File::create(&config_path).unwrap();
        write!(
            config_file,
            r#"
[locations.home]
longitude = 10.7522
"#
        )
        .unwrap();

        let result = Config::from_files(&[config_path]);
        assert!(result.is_err(), "Should fail when latitude is missing");

        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("latitude"));
        assert!(err_msg.contains("required"));

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_validation_error_missing_longitude() {
        let temp_dir = std::env::temp_dir().join("hearthd_test_missing_longitude");
        fs::create_dir_all(&temp_dir).unwrap();

        let config_path = temp_dir.join("config.toml");
        let mut config_file = fs::File::create(&config_path).unwrap();
        write!(
            config_file,
            r#"
[locations.home]
latitude = 59.9139
"#
        )
        .unwrap();

        let result = Config::from_files(&[config_path]);
        assert!(result.is_err(), "Should fail when longitude is missing");

        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("longitude"));
        assert!(err_msg.contains("required"));

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_validation_error_invalid_default_location() {
        let temp_dir = std::env::temp_dir().join("hearthd_test_invalid_default");
        fs::create_dir_all(&temp_dir).unwrap();

        let config_path = temp_dir.join("config.toml");
        let mut config_file = fs::File::create(&config_path).unwrap();
        write!(
            config_file,
            r#"
[logging]
level = "info"

[locations]
default = "nonexistent"

[locations.home]
latitude = 59.9139
longitude = 10.7522
"#
        )
        .unwrap();

        let result = Config::from_files(&[config_path]);
        assert!(
            result.is_err(),
            "Should fail when default location doesn't exist"
        );

        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("nonexistent"));
        assert!(err_msg.contains("not found"));

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_logging_overrides() {
        let temp_dir = std::env::temp_dir().join("hearthd_test_logging_overrides");
        fs::create_dir_all(&temp_dir).unwrap();

        let config_path = temp_dir.join("config.toml");
        let mut config_file = fs::File::create(&config_path).unwrap();
        write!(
            config_file,
            r#"
[logging]
level = "info"

[logging.overrides]
"hearthd::api" = "debug"
"hearthd::db" = "trace"
"other::module" = "warn"
"#
        )
        .unwrap();

        let result = Config::from_files(&[config_path]);
        assert!(result.is_ok(), "Config with overrides should load");

        let (config, diagnostics) = result.unwrap();
        assert_eq!(diagnostics.0.len(), 0);
        assert_eq!(config.logging.level, LogLevel::Info);
        assert_eq!(config.logging.overrides.len(), 3);
        assert_eq!(
            config.logging.overrides.get("hearthd::api"),
            Some(&LogLevel::Debug)
        );
        assert_eq!(
            config.logging.overrides.get("hearthd::db"),
            Some(&LogLevel::Trace)
        );
        assert_eq!(
            config.logging.overrides.get("other::module"),
            Some(&LogLevel::Warn)
        );

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_location_with_all_fields() {
        let temp_dir = std::env::temp_dir().join("hearthd_test_location_full");
        fs::create_dir_all(&temp_dir).unwrap();

        let config_path = temp_dir.join("config.toml");
        let mut config_file = fs::File::create(&config_path).unwrap();
        write!(
            config_file,
            r#"
[locations.oslo]
latitude = 59.9139
longitude = 10.7522
elevation_m = 23.0
timezone = "Europe/Oslo"
"#
        )
        .unwrap();

        let result = Config::from_files(&[config_path]);
        assert!(result.is_ok());

        let (config, _) = result.unwrap();
        let oslo = config.locations.locations.get("oslo").unwrap();
        assert_eq!(oslo.latitude, 59.9139);
        assert_eq!(oslo.longitude, 10.7522);
        assert_eq!(oslo.elevation_m, Some(23.0));
        assert_eq!(oslo.timezone, Some("Europe/Oslo".to_string()));

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_multiple_locations() {
        let temp_dir = std::env::temp_dir().join("hearthd_test_multiple_locations");
        fs::create_dir_all(&temp_dir).unwrap();

        let config_path = temp_dir.join("config.toml");
        let mut config_file = fs::File::create(&config_path).unwrap();
        write!(
            config_file,
            r#"
[locations]
default = "home"

[locations.home]
latitude = 59.9139
longitude = 10.7522
elevation_m = 10.0
timezone = "Europe/Oslo"

[locations.work]
latitude = 59.9110
longitude = 10.7579

[locations.cabin]
latitude = 60.5
longitude = 11.0
elevation_m = 450.0
"#
        )
        .unwrap();

        let result = Config::from_files(&[config_path]);
        assert!(result.is_ok());

        let (config, diagnostics) = result.unwrap();
        assert_eq!(diagnostics.0.len(), 0);
        assert_eq!(config.locations.default, Some("home".to_string()));
        assert_eq!(config.locations.locations.len(), 3);
        assert!(config.locations.locations.contains_key("home"));
        assert!(config.locations.locations.contains_key("work"));
        assert!(config.locations.locations.contains_key("cabin"));

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_all_log_levels() {
        for (level_str, level_enum) in [
            ("trace", LogLevel::Trace),
            ("debug", LogLevel::Debug),
            ("info", LogLevel::Info),
            ("warn", LogLevel::Warn),
            ("error", LogLevel::Error),
        ] {
            let temp_dir =
                std::env::temp_dir().join(format!("hearthd_test_loglevel_{}", level_str));
            fs::create_dir_all(&temp_dir).unwrap();

            let config_path = temp_dir.join("config.toml");
            let mut config_file = fs::File::create(&config_path).unwrap();
            write!(
                config_file,
                r#"
[logging]
level = "{}"
"#,
                level_str
            )
            .unwrap();

            let result = Config::from_files(&[config_path]);
            assert!(result.is_ok(), "Log level {} should be valid", level_str);

            let (config, _) = result.unwrap();
            assert_eq!(config.logging.level, level_enum);

            fs::remove_dir_all(&temp_dir).ok();
        }
    }

    #[test]
    fn test_complex_multi_file_merge() {
        let temp_dir = std::env::temp_dir().join("hearthd_test_complex_merge");
        fs::create_dir_all(&temp_dir).unwrap();

        // Base config with logging
        let base_path = temp_dir.join("base.toml");
        let mut base_file = fs::File::create(&base_path).unwrap();
        write!(
            base_file,
            r#"
[logging]
level = "info"

[logging.overrides]
"hearthd" = "debug"
"#
        )
        .unwrap();

        // Locations config
        let locations_path = temp_dir.join("locations.toml");
        let mut locations_file = fs::File::create(&locations_path).unwrap();
        write!(
            locations_file,
            r#"
[locations]
default = "home"

[locations.home]
latitude = 59.9139
longitude = 10.7522
"#
        )
        .unwrap();

        // Additional overrides
        let overrides_path = temp_dir.join("overrides.toml");
        let mut overrides_file = fs::File::create(&overrides_path).unwrap();
        write!(
            overrides_file,
            r#"
[logging.overrides]
"external::lib" = "warn"

[locations.work]
latitude = 60.0
longitude = 11.0
"#
        )
        .unwrap();

        let result = Config::from_files(&[
            base_path.clone(),
            locations_path.clone(),
            overrides_path.clone(),
        ]);
        assert!(result.is_ok());

        let (config, diagnostics) = result.unwrap();
        assert_eq!(diagnostics.0.len(), 0);
        assert_eq!(config.logging.level, LogLevel::Info);
        assert_eq!(config.logging.overrides.len(), 2);
        assert_eq!(config.locations.default, Some("home".to_string()));
        assert_eq!(config.locations.locations.len(), 2);

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_diagnostics_output_format() {
        let temp_dir = std::env::temp_dir().join("hearthd_test_diagnostics_format");
        fs::create_dir_all(&temp_dir).unwrap();

        let config_path = temp_dir.join("config.toml");
        let mut config_file = fs::File::create(&config_path).unwrap();
        write!(config_file, "").unwrap(); // Empty file

        let result = Config::from_files(&[config_path]);
        assert!(result.is_ok(), "Empty config should succeed with warning");

        let (_config, diagnostics) = result.unwrap();
        assert_eq!(diagnostics.0.len(), 1);
        assert!(diagnostics.0[0].is_warning());

        // Test that format_diagnostics produces output
        let output = hearthd_config::format_diagnostics(&diagnostics.0);
        assert!(!output.is_empty());
        assert!(output.contains("Warning"));

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn mqtt_integration_config() {
        let (config, diagnostics) = load_single(
            "mqtt",
            r#"
[integrations.mqtt]
broker = "mq.lan"
port = 1883
client_id = "hearthd"
username = "hearth"
"#,
        )
        .unwrap();

        assert!(diagnostics.0.is_empty());
        let mqtt = config.integrations.mqtt.expect("mqtt configured");
        assert_eq!(mqtt.broker, "mq.lan");
        assert_eq!(mqtt.port, 1883);
        assert_eq!(mqtt.client_id, "hearthd");
        assert_eq!(mqtt.discovery_prefix, "homeassistant");
        assert_eq!(mqtt.username.as_deref(), Some("hearth"));
        assert_eq!(mqtt.password, None);
    }

    #[test]
    fn mqtt_integration_config_reports_every_problem() {
        let err = load_single(
            "mqtt_invalid",
            r#"
[integrations.mqtt]
port = "1883"
"#,
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains("'integrations.mqtt.broker'"), "{err}");
        assert!(err.contains("'integrations.mqtt.port'"), "{err}");
        assert!(err.contains("'integrations.mqtt.client_id'"), "{err}");
    }

    #[cfg(feature = "voice")]
    #[test]
    fn voice_config() {
        let (config, diagnostics) = load_single(
            "voice",
            r#"
[voice.transcriber]
host = "whisper.lan"
"#,
        )
        .unwrap();

        assert!(diagnostics.0.is_empty());
        let voice = config.voice.expect("voice configured");
        assert_eq!(voice.end_of_speech_silence_ms, 700);
        assert_eq!(voice.transcriber.host, "whisper.lan");
        assert_eq!(voice.transcriber.port, 10300);
    }

    #[cfg(feature = "voice")]
    #[test]
    fn voice_is_off_unless_configured() {
        let (config, _) = load_single("no_voice", "[http]\nport = 9000\n").unwrap();
        assert!(config.voice.is_none());
    }

    #[cfg(feature = "voice")]
    #[test]
    fn voice_config_needs_a_transcriber() {
        let errors = load_errors("voice_invalid", "[voice]\nend_of_speech_silence_ms = 500\n");
        insta::assert_snapshot!(errors, @"
        Error: Validation error in 'voice.transcriber.host'
           ╭─[ config.toml:1:1 ]
           │
         1 │ [voice]
           │ ───┬───  
           │    ╰───── host is required
        ───╯
        ");
    }

    #[test]
    fn snapcast_integration_config() {
        let (config, diagnostics) = load_single(
            "snapcast",
            r#"
[integrations.snapcast]
host = "snap.lan"
reconnect_interval_ms = 250
"#,
        )
        .unwrap();

        assert!(diagnostics.0.is_empty());
        let snapcast = config.integrations.snapcast.expect("snapcast configured");
        assert_eq!(snapcast.host, "snap.lan");
        assert_eq!(snapcast.port, 1705);
        assert_eq!(snapcast.reconnect_interval_ms, 250);
    }

    #[test]
    fn snapcast_integration_config_needs_a_host() {
        let errors = load_errors("snapcast_invalid", "[integrations.snapcast]\nport = 1705\n");

        insta::assert_snapshot!(errors, @"
        Error: Validation error in 'integrations.snapcast.host'
           ╭─[ config.toml:1:1 ]
           │
         1 │ [integrations.snapcast]
           │ ───────────┬───────────  
           │            ╰───────────── host is required
        ───╯
        ");
    }

    #[test]
    fn ecoflow_credentials_can_live_in_their_own_file() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main.toml");
        fs::write(
            &main,
            r#"
[integrations.ecoflow.devices.wave]
serial = "KT21ZCH4HG170012"
name = "Bedroom AC"
"#,
        )
        .unwrap();
        let secrets = dir.path().join("secrets.toml");
        fs::write(
            &secrets,
            r#"
[integrations.ecoflow]
email = "someone@example.com"
password = "hunter2"
"#,
        )
        .unwrap();

        let (config, diagnostics) = Config::from_files(&[main, secrets]).unwrap();

        assert!(diagnostics.0.is_empty());
        let ecoflow = config.integrations.ecoflow.expect("ecoflow configured");
        assert_eq!(ecoflow.email, "someone@example.com");
        assert_eq!(ecoflow.password, "hunter2");
        assert_eq!(ecoflow.devices["wave"].serial, "KT21ZCH4HG170012");
        assert_eq!(ecoflow.devices["wave"].name.as_deref(), Some("Bedroom AC"));
    }

    #[test]
    fn ecoflow_device_needs_a_serial() {
        let errors = load_errors(
            "ecoflow_invalid",
            r#"
[integrations.ecoflow]
email = "someone@example.com"
password = "hunter2"

[integrations.ecoflow.devices.wave]
name = "Bedroom AC"
"#,
        );

        insta::assert_snapshot!(errors, @"
        Error: Validation error in 'integrations.ecoflow.devices.wave.serial'
           ╭─[ config.toml:6:1 ]
           │
         6 │ [integrations.ecoflow.devices.wave]
           │ ─────────────────┬─────────────────  
           │                  ╰─────────────────── serial is required
        ───╯
        ");
    }

    #[test]
    fn metno_locations_from_every_file_are_joined() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home.toml");
        fs::write(&home, "[integrations.metno]\nlocations = [\"home\"]\n").unwrap();
        let away = dir.path().join("away.toml");
        fs::write(
            &away,
            "[integrations.metno]\nlocations = [\"cabin\", \"work\"]\n",
        )
        .unwrap();

        let (config, diagnostics) = Config::from_files(&[home, away]).unwrap();

        assert!(diagnostics.0.is_empty());
        let metno = config.integrations.metno.expect("metno configured");
        assert_eq!(metno.locations, ["home", "cabin", "work"]);
    }

    #[test]
    fn metno_locations_default_to_none() {
        let (config, _) = load_single("metno_empty", "[integrations.metno]\n").unwrap();

        let metno = config.integrations.metno.expect("metno configured");
        assert!(metno.locations.is_empty());
    }

    #[test]
    fn wol_host_problems_are_reported_together() {
        let errors = load_errors(
            "wol_invalid",
            r#"
[integrations.wake_on_lan.hosts.lab_server]
host = "192.168.1.50"
port = "9"
"#,
        );

        insta::assert_snapshot!(errors, @r#"
        Error: Validation error in 'integrations.wake_on_lan.hosts.lab_server.mac'
           ╭─[ config.toml:2:1 ]
           │
         2 │ [integrations.wake_on_lan.hosts.lab_server]
           │ ─────────────────────┬─────────────────────  
           │                      ╰─────────────────────── mac is required
        ───╯
        Error: Validation error in 'integrations.wake_on_lan.hosts.lab_server.port'
           ╭─[ config.toml:4:8 ]
           │
         4 │ port = "9"
           │        ─┬─  
           │         ╰─── invalid type: string "9", expected u16
        ───╯
        "#);
    }

    #[test]
    fn test_wol_integration_config() {
        let temp_dir = std::env::temp_dir().join("hearthd_test_wol");
        fs::create_dir_all(&temp_dir).unwrap();

        let config_path = temp_dir.join("wake_on_lan.toml");
        let mut config_file = fs::File::create(&config_path).unwrap();
        write!(
            config_file,
            r#"
[integrations.wake_on_lan]

[integrations.wake_on_lan.hosts.lab_server]
host = "192.168.1.50"
mac = "AA:BB:CC:DD:EE:FF"
name = "Lab server"

[integrations.wake_on_lan.hosts.workstation]
host = "192.168.1.51"
mac = "DE-AD-BE-EF-00-01"
port = 7
broadcast = "192.168.1.255"
"#
        )
        .unwrap();

        let (config, diagnostics) = Config::from_files(&[config_path]).expect("config should load");
        assert_eq!(diagnostics.0.len(), 0, "Expected no diagnostics");

        let wake_on_lan = config
            .integrations
            .wake_on_lan
            .expect("wake_on_lan integration configured");
        assert_eq!(wake_on_lan.ping_timeout_ms, 2_000);

        let lab = &wake_on_lan.hosts["lab_server"];
        assert_eq!(lab.host, "192.168.1.50");
        assert_eq!(lab.mac, "AA:BB:CC:DD:EE:FF");
        assert_eq!(lab.name.as_deref(), Some("Lab server"));
        assert_eq!(lab.port, 9);
        assert_eq!(lab.ping_interval_ms, 30_000);
        // Unset broadcast/netmask default to None and are resolved at runtime.
        assert_eq!(lab.broadcast, None);
        assert_eq!(lab.netmask, None);

        let ws = &wake_on_lan.hosts["workstation"];
        assert_eq!(ws.port, 7);
        assert_eq!(ws.broadcast.as_deref(), Some("192.168.1.255"));
        assert_eq!(ws.name, None);

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn apc_integration_config() {
        let (config, diagnostics) = load_single(
            "apc",
            r#"
[integrations.apc.pdus.rack]
model = "apc_ap7921"
host = "10.0.0.2"
write_community = "secret"

[integrations.apc.pdus.rack.outlets.3]
switchable = false

[integrations.apc.pdus.rack.outlets.8]
enabled = false
"#,
        )
        .unwrap();

        assert!(diagnostics.0.is_empty());
        let apc = config.integrations.apc.expect("apc configured");
        let rack = &apc.pdus["rack"];
        assert_eq!(rack.model.to_string(), "apc_ap7921");
        assert_eq!(rack.write_community, "secret");
        assert_eq!(rack.port, 161);
        assert_eq!(rack.read_community, "public");
        assert_eq!(rack.poll_interval_ms, 10_000);
        assert_eq!(rack.timeout_ms, 2_000);

        let outlets = &rack.outlets;
        assert_eq!(outlets.len(), 2);
        assert!(outlets[&3].enabled);
        assert!(!outlets[&3].switchable);
        assert!(!outlets[&8].enabled);
        assert!(outlets[&8].switchable);
    }

    #[test]
    fn apc_unknown_model_and_outlets_are_reported_in_place() {
        let errors = load_errors(
            "apc_invalid",
            r#"
[integrations.apc.pdus.rack]
model = "apc_ap9999"
host = "10.0.0.2"
write_community = "secret"

[integrations.apc.pdus.other]
model = "apc_ap7921"
host = "10.0.0.3"
write_community = "secret"
outlets.0.enabled = false
outlets.9.enabled = false

[integrations.apc.pdus.spare]
model = "apc_ap7921"
host = "10.0.0.4"
write_community = "secret"
outlets.three.enabled = false
"#,
        );

        insta::assert_snapshot!(errors, @r#"
        Error: Validation error in 'integrations.apc.pdus.other.outlets.0'
            ╭─[ config.toml:11:9 ]
            │
         11 │ outlets.0.enabled = false
            │         ┬  
            │         ╰── apc_ap7921 has outlets 1 to 8, not 0
        ────╯
        Error: Validation error in 'integrations.apc.pdus.other.outlets.9'
            ╭─[ config.toml:12:9 ]
            │
         12 │ outlets.9.enabled = false
            │         ┬  
            │         ╰── apc_ap7921 has outlets 1 to 8, not 9
        ────╯
        Error: Validation error in 'integrations.apc.pdus.rack.model'
           ╭─[ config.toml:3:9 ]
           │
         3 │ model = "apc_ap9999"
           │         ──────┬─────  
           │               ╰─────── unknown variant `apc_ap9999`, expected `apc_ap7921`
        ───╯
        Error: Validation error in 'integrations.apc.pdus.spare.outlets.three'
            ╭─[ config.toml:18:9 ]
            │
         18 │ outlets.three.enabled = false
            │         ──┬──  
            │           ╰──── invalid key: invalid digit found in string
        ────╯
        "#);
    }
}
