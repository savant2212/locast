# Spec Delta

## MODIFIED Requirements

### Requirement: Server transcodes audio on the fly
The system SHALL transcode source audio on demand into a client-playable encoding when serving a track.

#### Scenario: Source format requires transcoding
- **WHEN** a requested track's source format is not served directly in a client-playable form
- **THEN** the system transcodes it on the fly and delivers the transcoded audio

#### Scenario: Transcoding failure is reported
- **WHEN** a requested track cannot be decoded or transcoded
- **THEN** the system returns an error indicating the track is unavailable and the client can request a different track