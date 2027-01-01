# Spec Delta

## MODIFIED Requirements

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