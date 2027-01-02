# audio-delivery Delta

## ADDED Requirements

### Requirement: Segment tracks stream their segment only
A track derived from cue segmentation (a segment track) SHALL be served as a discrete stream containing only its segment's audio: the system transcodes the source file from the segment's offsets and delivers the result with the same range/seek, quality-rung, cache-artifact, warm-set and outage semantics that apply to any track — keyed per segment track id, so each segment owns its own artifacts and its own client-cache identity.

#### Scenario: Segment stream contains only the segment
- **WHEN** a client requests a segment track's stream
- **THEN** the response contains only that segment's audio (duration matching the segment, not the source file) with normal range/seek semantics within it

#### Scenario: Segments cache and warm per track
- **WHEN** a segment track is served or warmed
- **THEN** its transcode artifact is keyed by the segment track id (quality, source fingerprint) and participates in warm-set fill, registry tracking and eviction like any other track

#### Scenario: Outage serving is per segment
- **WHEN** a segment track is requested while its library root is unreachable
- **THEN** serving follows the existing cache-first/outage rules for that segment's artifacts (Ready artifact serves; otherwise a retryable service-unavailable error)