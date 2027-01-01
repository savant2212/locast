# Spec Delta

## MODIFIED Requirements

### Requirement: System records per-user playback feedback
The system SHALL record per-user feedback events for tracks, including like, dislike, and skip (with listened position/duration), together with playback history needed for sequencing decisions.

#### Scenario: Like or dislike is recorded
- **WHEN** an authenticated user marks a track as liked or disliked
- **THEN** the system stores that feedback for that user and track

#### Scenario: Skip is recorded with context
- **WHEN** an authenticated user skips a track before it finishes
- **THEN** the system records a skip event for that user and track including how much of the track was heard

#### Scenario: Abandoned partial listen is recorded without a signal
- **WHEN** a track is neither skipped nor completed (e.g. the client is closed mid-track)
- **THEN** the system records a partial playback event with the listened position for the recent-repeat window and produces no preference signal