//! Deterministischer [`MockLlmAnalyzer`] für Offline-Tests, CI und Demos.

use std::sync::Mutex;

use crate::llm::{
    AnalysisRequest, AudioInput, ChapterIdentification, LlmAnalyzer, LlmError, RawMergeSuggestion,
    SuggestedMetadata,
};
use crate::model::BetweenTrackPause;
use crate::snapper::SplitProposal;
use crate::transcript::ChapterEntry;

/// Konfigurierbarer, deterministischer [`LlmAnalyzer`] ohne Netzwerkzugriffe.
#[derive(Debug)]
pub struct MockLlmAnalyzer {
    chapter_response: Option<ChapterIdentification>,
    suggestion_response: Option<RawMergeSuggestion>,
    identify_error: Option<String>,
    analyze_error: Option<String>,
    identify_calls: Mutex<Vec<(AudioInput, Vec<ChapterEntry>)>>,
    analyze_calls: Mutex<Vec<AnalysisRequest>>,
}

impl Default for MockLlmAnalyzer {
    fn default() -> Self {
        Self::deterministic()
    }
}

impl MockLlmAnalyzer {
    /// Erzeugt einen Mock, der deterministisch aus den übergebenen Eingaben antwortet.
    #[must_use]
    pub fn deterministic() -> Self {
        Self {
            chapter_response: None,
            suggestion_response: None,
            identify_error: None,
            analyze_error: None,
            identify_calls: Mutex::new(Vec::new()),
            analyze_calls: Mutex::new(Vec::new()),
        }
    }

    /// Erzeugt einen Mock mit fest vorgegebenen Antworten für Schritt A und Schritt B.
    #[must_use]
    pub fn new(chapter: ChapterIdentification, suggestion: RawMergeSuggestion) -> Self {
        Self {
            chapter_response: Some(chapter),
            suggestion_response: Some(suggestion),
            ..Self::deterministic()
        }
    }

    /// Setzt eine feste Antwort für [`LlmAnalyzer::identify_chapter`].
    #[must_use]
    pub fn with_chapter(mut self, chapter: ChapterIdentification) -> Self {
        self.chapter_response = Some(chapter);
        self
    }

    /// Setzt eine feste Antwort für [`LlmAnalyzer::analyze_merge_plan`].
    #[must_use]
    pub fn with_suggestion(mut self, suggestion: RawMergeSuggestion) -> Self {
        self.suggestion_response = Some(suggestion);
        self
    }

    /// Injiziert einen Fehler für [`LlmAnalyzer::identify_chapter`].
    #[must_use]
    pub fn with_identify_error(mut self, reason: impl Into<String>) -> Self {
        self.identify_error = Some(reason.into());
        self
    }

    /// Injiziert einen Fehler für [`LlmAnalyzer::analyze_merge_plan`].
    #[must_use]
    pub fn with_analyze_error(mut self, reason: impl Into<String>) -> Self {
        self.analyze_error = Some(reason.into());
        self
    }

    /// Gibt alle protokollierten Aufrufe von [`LlmAnalyzer::identify_chapter`] zurück.
    #[must_use]
    pub fn identify_calls(&self) -> Vec<(AudioInput, Vec<ChapterEntry>)> {
        self.identify_calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Gibt alle protokollierten Aufrufe von [`LlmAnalyzer::analyze_merge_plan`] zurück.
    #[must_use]
    pub fn analyze_calls(&self) -> Vec<AnalysisRequest> {
        self.analyze_calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

#[async_trait::async_trait]
impl LlmAnalyzer for MockLlmAnalyzer {
    fn provider_name(&self) -> &'static str {
        "mock"
    }

    async fn identify_chapter(
        &self,
        first_track: &AudioInput,
        toc: &[ChapterEntry],
    ) -> Result<ChapterIdentification, LlmError> {
        first_track.validate()?;
        self.identify_calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((first_track.clone(), toc.to_vec()));
        if let Some(reason) = &self.identify_error {
            return Err(LlmError::MockError {
                reason: reason.clone(),
            });
        }
        let chapter = self
            .chapter_response
            .clone()
            .unwrap_or_else(|| default_chapter_for_toc(toc));
        chapter.validate(toc.len())?;
        Ok(chapter)
    }

    async fn analyze_merge_plan(
        &self,
        request: &AnalysisRequest,
    ) -> Result<RawMergeSuggestion, LlmError> {
        request.validate()?;
        self.analyze_calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request.clone());
        if let Some(reason) = &self.analyze_error {
            return Err(LlmError::MockError {
                reason: reason.clone(),
            });
        }
        let suggestion = self
            .suggestion_response
            .clone()
            .unwrap_or_else(|| build_default_suggestion(request));
        suggestion.validate(&request.track_indices())?;
        Ok(suggestion)
    }
}

fn default_chapter_for_toc(toc: &[ChapterEntry]) -> ChapterIdentification {
    let Some(first) = toc.first() else {
        return ChapterIdentification {
            book_title: "Unbekanntes Buch".to_owned(),
            chapter_number: Some(1),
            chapter_title: "Kapitel 1".to_owned(),
            output_basename: "Unbekanntes Buch - Kapitel 1".to_owned(),
            matched_toc_index: None,
            reasoning: "Deterministischer Fallback ohne Inhaltsverzeichnis".to_owned(),
        };
    };
    let book_title = first
        .book_title
        .clone()
        .unwrap_or_else(|| "Unbekanntes Buch".to_owned());
    let chapter_title = first.canonical_title.clone();
    ChapterIdentification {
        output_basename: format!("{book_title} - {chapter_title}"),
        book_title,
        chapter_number: first.chapter_number,
        chapter_title,
        matched_toc_index: Some(first.toc_index),
        reasoning: "Deterministische Auswahl des ersten Inhaltsverzeichnis-Eintrags".to_owned(),
    }
}

fn build_default_suggestion(request: &AnalysisRequest) -> RawMergeSuggestion {
    let track_order = request.track_indices();
    let between_track_pauses = track_order
        .windows(2)
        .map(|pair| BetweenTrackPause {
            after_track_index: pair[0],
            duration_sec: request.pause_policy.between_tracks_sec,
            reason: "Standardpause zwischen Tracks".to_owned(),
        })
        .collect();
    let internal_splits = first_silence_split(request).into_iter().collect();
    let metadata = default_metadata_for_request(request);
    RawMergeSuggestion {
        track_order,
        between_track_pauses,
        internal_splits,
        metadata,
        notes: vec!["Erzeugt durch MockLlmAnalyzer".to_owned()],
    }
}

fn first_silence_split(request: &AnalysisRequest) -> Option<SplitProposal> {
    let track = request
        .tracks
        .iter()
        .find(|item| !item.silence_intervals.is_empty())?;
    let interval = track.silence_intervals.first()?;
    Some(SplitProposal {
        track_index: track.track_index,
        llm_timestamp_sec: interval.mid_sec,
        pause_duration_sec: request.pause_policy.after_title_sec,
        anchor_before: String::new(),
        anchor_after: String::new(),
        reason: "Deterministischer Mock-Split am ersten Stille-Kandidaten".to_owned(),
    })
}

fn default_metadata_for_request(request: &AnalysisRequest) -> SuggestedMetadata {
    let Some(chapter) = &request.chapter else {
        return SuggestedMetadata {
            title: "Kapitel 1".to_owned(),
            output_filename: "Kapitel 1.mp3".to_owned(),
            ..SuggestedMetadata::default()
        };
    };
    SuggestedMetadata {
        title: chapter.chapter_title.clone(),
        album: chapter.book_title.clone(),
        description: format!("{} - {}", chapter.book_title, chapter.chapter_title),
        track_number: chapter.chapter_number.map(|num| num.max(1)),
        output_filename: format!("{}.mp3", chapter.output_basename),
        ..SuggestedMetadata::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PausePolicy;
    use crate::model::SilenceInterval;
    use crate::transcript::ChapterKind;

    fn sample_entry() -> ChapterEntry {
        ChapterEntry {
            toc_index: 0,
            kind: ChapterKind::Chapter(58),
            chapter_number: Some(58),
            heading: "Kapitel 58".to_owned(),
            canonical_title: "Kapitel 58".to_owned(),
            subtitle: None,
            annotation: None,
            book_title: Some("Der Antichrist".to_owned()),
            part_title: None,
            track_number: 59,
            has_bonus_section: false,
            bonus_heading: None,
            alternative_count: 0,
        }
    }

    async fn run_via_trait(
        analyzer: &dyn LlmAnalyzer,
        first_track: &AudioInput,
        toc: &[ChapterEntry],
        request: &AnalysisRequest,
    ) -> Result<(ChapterIdentification, RawMergeSuggestion), LlmError> {
        let chapter = analyzer.identify_chapter(first_track, toc).await?;
        let suggestion = analyzer.analyze_merge_plan(request).await?;
        Ok((chapter, suggestion))
    }

    #[tokio::test]
    async fn deterministic_mock_works_polymorphically_and_records_calls() {
        let mock = MockLlmAnalyzer::deterministic();
        let silence = SilenceInterval::from_bounds(3.0, 4.0).expect("silence");
        let track1 = AudioInput {
            silence_intervals: vec![silence],
            duration_sec: Some(15.0),
            ..AudioInput::from_path(1, "track1.mp3")
        };
        let track2 = AudioInput::from_path(2, "track2.mp3");
        let toc = vec![sample_entry()];
        let request = AnalysisRequest {
            tracks: vec![track1.clone(), track2],
            rendered_prompt: "Analysiere die Tracks.".to_owned(),
            chapter: Some(default_chapter_for_toc(&toc)),
            transcript_excerpt: None,
            pause_policy: PausePolicy::default(),
        };

        let boxed: Box<dyn LlmAnalyzer> = Box::new(mock);
        assert_eq!(boxed.provider_name(), "mock");
        let (chapter, suggestion) = run_via_trait(boxed.as_ref(), &track1, &toc, &request)
            .await
            .expect("mock should succeed");

        assert_eq!(chapter.book_title, "Der Antichrist");
        assert_eq!(chapter.matched_toc_index, Some(0));
        assert_eq!(suggestion.track_order, vec![1, 2]);
        assert_eq!(suggestion.between_track_pauses.len(), 1);
        assert_eq!(suggestion.internal_splits.len(), 1);
        assert_eq!(suggestion.internal_splits[0].llm_timestamp_sec, 3.5);
        assert_eq!(
            suggestion.metadata.output_filename,
            "Der Antichrist - Kapitel 58.mp3"
        );
    }

    #[tokio::test]
    async fn mock_supports_error_injection_and_call_inspection() {
        let mock = MockLlmAnalyzer::deterministic()
            .with_identify_error("simulierter Fehler A")
            .with_analyze_error("simulierter Fehler B");
        let track = AudioInput::from_path(1, "track1.mp3");
        let request = AnalysisRequest {
            tracks: vec![track.clone()],
            rendered_prompt: "Prompt".to_owned(),
            chapter: None,
            transcript_excerpt: None,
            pause_policy: PausePolicy::default(),
        };

        let err_a = mock
            .identify_chapter(&track, &[])
            .await
            .expect_err("expected identify error");
        let err_b = mock
            .analyze_merge_plan(&request)
            .await
            .expect_err("expected analyze error");
        assert!(matches!(err_a, LlmError::MockError { .. }));
        assert!(matches!(err_b, LlmError::MockError { .. }));
        assert_eq!(mock.identify_calls().len(), 1);
        assert_eq!(mock.analyze_calls().len(), 1);
    }
}
