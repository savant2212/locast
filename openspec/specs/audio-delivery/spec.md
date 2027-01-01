# audio-delivery Specification

## Purpose

Deliver catalog tracks to the PWA as discrete audio streams with on-the-fly transcoding and per-track quality selection that adapts to client-measured throughput.

## Requirements

### Requirement: Tracks are delivered as discrete HTTP streams
The system SHALL serve an authenticated user's requested track as a discrete audio stream that supports HTTP range requests for seeking.

#### Scenario: Client requests a track stream
- **WHEN** an authenticated client requests a track selected for that user
- **THEN** the system returns the track audio as a streamable HTTP response

#### Scenario: Client seeks within a track
- **WHEN** a client issues an HTTP range request for a track being served
- **THEN** the system returns the requested byte range so playback can seek or resume

### Requirement: Server transcodes audio on the fly
The system SHALL transcode source audio on demand into a browser-playable encoding when serving a track.

#### Scenario: Source format requires transcoding
- **WHEN** a requested track's source format is not served directly in a browser-compatible form
- **THEN** the system transcodes it on the fly and delivers the transcoded audio

#### Scenario: Transcoding failure is reported
- **WHEN** a requested track cannot be decoded or transcoded
- **THEN** the system returns an error indicating the track is unavailable and the client can request a different track

### Requirement: Per-track quality adapts to throughput
The system SHALL select a transcoding quality for each requested track based on client-provided throughput or an explicit quality selection, using a bounded set of supported quality levels.

#### Scenario: Client requests a quality suited to throughput
- **WHEN** a client requests a track and indicates a supported quality level derived from measured throughput
- **THEN** the system serves that track at the requested quality level

#### Scenario: Unknown quality falls back safely
- **WHEN** a client requests an unsupported quality level
- **THEN** the system serves the track at a defined default quality level

### Requirement: Serving continues from cache during library outage
The system SHALL serve a track from a Ready cache artifact without accessing its source file. When the chosen source is unreachable and no artifact exists for the requested quality rung, the system SHALL return a retryable service-unavailable error rather than not-found, so clients can skip to another track — unless a Ready artifact exists at a quality rung below the requested rung, in which case the system SHALL serve the highest such rung's artifact and record the substitution in the log, so the substitution is never silent. The system SHALL NOT substitute a higher quality rung than the one requested: a client that measured scarce throughput must never receive a stream that could stutter. During an outage, a requested rung without a cached artifact SHALL NOT be silently substituted with a different rung.

#### Scenario: Cached track plays while the mount is down
- **WHEN** a track whose default-quality artifact is cached is requested while its library root is unreachable
- **THEN** the artifact is served with the usual range/seek semantics without any source-file access

#### Scenario: Outage miss is retryable, not absent
- **WHEN** a track is requested with no cached artifact at or below the requested rung and its source is unreachable
- **THEN** the response is a retryable service-unavailable error, not not-found, and the track remains known to the system

#### Scenario: Outage serves a lower cached rung instead of failing
- **WHEN** the chosen source is unreachable, no artifact exists for the requested quality rung, and a Ready artifact exists at a lower rung
- **THEN** the system serves the highest such rung's artifact without source-file access and logs the substitution (requested rung, served rung)

#### Scenario: Requested rung is not substituted during outage
- **WHEN** a client requests a quality rung that has no cached artifact while the source is unreachable and no lower-rung artifact exists
- **THEN** the request fails retryably and the client advances to another track instead of receiving a higher rung

#### Scenario: Normal operation is unchanged
- **WHEN** the source is reachable
- **THEN** serving behaves as before: a cache hit serves the artifact and a miss transcodes on demand at the requested rung, even when lower-rung artifacts exist
