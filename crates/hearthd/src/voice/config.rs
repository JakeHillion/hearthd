use hearthd_config::FromConfig;

/// Configuration for hearthd voice.
#[derive(Debug, Clone, FromConfig)]
pub struct Config {
    /// How much silence ends a spoken command, in milliseconds (default: 700).
    #[config(default = 700)]
    pub end_of_speech_silence_ms: u64,

    /// The Wyoming speech-to-text server that commands are sent to.
    pub transcriber: TranscriberConfig,
}

#[derive(Debug, Clone, FromConfig)]
pub struct TranscriberConfig {
    /// Hostname or IP address of the Wyoming server.
    pub host: String,

    /// TCP port of the Wyoming server (default: 10300).
    #[config(default = 10300)]
    pub port: u16,
}
