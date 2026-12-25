//! Strukturierte Logging-Initialisierung über `tracing-subscriber` auf `stderr`.

use tracing_subscriber::EnvFilter;

/// Baut den `EnvFilter` für die gewünschte Verbositätsstufe (respektiert `RUST_LOG`).
#[must_use]
pub fn default_filter_directive(verbosity: u8) -> &'static str {
    match verbosity {
        0 => "merge_tracks=info,merge_tracks_core=info,warn",
        1 => "merge_tracks=debug,merge_tracks_core=debug,info",
        _ => "trace",
    }
}

/// Initialisiert das globale `tracing`-Logging auf `stderr` ohne Secret-Ausgaben.
pub fn init_tracing(verbosity: u8) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(default_filter_directive(verbosity)));
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .with_target(verbosity > 0)
        .without_time()
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_directive_scales_with_verbosity() {
        assert!(default_filter_directive(0).contains("info"));
        assert!(default_filter_directive(1).contains("debug"));
        assert_eq!(default_filter_directive(2), "trace");
        assert_eq!(default_filter_directive(5), "trace");
    }
}
