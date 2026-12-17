/// Estimated OpenAI price of one minute of `gpt-transcribe` audio, in USD. A
/// dictation is priced once, when it is recorded; a config.json model
/// override is estimated at this price too.
pub const TRANSCRIPTION_PRICE_PER_MINUTE: f64 = 0.0045;

/// Estimated USD cost for a dictation of `duration_seconds` recorded with
/// `transcription_model`. Audio-only dictations make no API call and cost $0.00.
#[must_use]
pub fn estimated_transcription_cost(duration_seconds: f64, transcription_model: &str) -> f64 {
    let model = transcription_model.trim();
    if model.is_empty() || model == crate::AUDIO_ONLY_MODEL {
        return 0.0;
    }
    duration_seconds.max(0.0) / 60.0 * TRANSCRIPTION_PRICE_PER_MINUTE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_only_and_empty_models_cost_zero() {
        assert_eq!(estimated_transcription_cost(120.0, ""), 0.0);
        assert_eq!(estimated_transcription_cost(120.0, "  "), 0.0);
        assert_eq!(
            estimated_transcription_cost(120.0, crate::AUDIO_ONLY_MODEL),
            0.0
        );
        assert!(
            (estimated_transcription_cost(60.0, crate::TRANSCRIPTION_MODEL)
                - TRANSCRIPTION_PRICE_PER_MINUTE)
                .abs()
                < f64::EPSILON
        );
    }
}
