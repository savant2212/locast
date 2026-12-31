# Spec Delta

## ADDED Requirements

### Requirement: Queue planning degrades to the cached set during library outage
When a library root is degraded, the sequencer SHALL restrict selections to now-playable tracks — tracks holding a cached artifact at the default quality rung whose source fingerprint matches the catalog. Upcoming queue entries that are no longer playable SHALL be replaced from the cached set on refill, preference machinery SHALL keep operating within the restricted set, and planning SHALL revert to the full catalog once the root recovers.

#### Scenario: Degraded picks come from cache
- **WHEN** a library root is degraded and the queue refills
- **THEN** every new selection is a track playable from cache

#### Scenario: Unplayable upcoming entry is replaced
- **WHEN** a root becomes degraded and an upcoming queue entry has no matching cached artifact
- **THEN** that entry is replaced from the cached set on the next refill

#### Scenario: Recovery re-widens the queue
- **WHEN** the root recovers
- **THEN** subsequent refills draw from the full catalog again

#### Scenario: Empty cache yields an explicit degraded state
- **WHEN** a root is degraded and no track is playable from cache
- **THEN** the queue reports an explicit empty/degraded state instead of looping retries