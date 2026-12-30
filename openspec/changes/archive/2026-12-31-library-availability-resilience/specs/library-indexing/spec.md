# Spec Delta

## ADDED Requirements

### Requirement: Root unavailability never marks catalog entries unavailable
The system SHALL mark file sources under a library root unavailable only when the scan's enumeration of that root completed without read errors. If the root or any directory walked during the scan could not be enumerated, the scan SHALL leave all existing file sources of that root untouched, and genuinely removed files SHALL still be marked unavailable by the next error-free scan.

#### Scenario: Poll scan runs while the mount is offline
- **WHEN** a scheduled scan cannot enumerate the library root (mount offline, permission failure)
- **THEN** every existing file source of that root remains available and the scan reports the enumeration failure

#### Scenario: Walk hits a read error partway
- **WHEN** a directory below the library root fails to enumerate during a scan
- **THEN** no file sources of that root are marked unavailable by that scan

#### Scenario: Healthy walk still marks removed files
- **WHEN** a scan completes its enumeration of the root without errors and a previously catalogued file is no longer present
- **THEN** that file source is marked unavailable, as before

### Requirement: Re-discovery restores availability without re-probing
The system SHALL clear the unavailable flag of a file source when a later scan re-discovers its file, including when the file's size and modification time match the catalogued values; recovery SHALL NOT require the file to change or a metadata re-probe to run.

#### Scenario: Mount returns with unchanged files
- **WHEN** a previously unavailable root becomes reachable again and a scan re-discovers its files unchanged
- **THEN** the previously flagged file sources become available again and playback of their tracks resumes

#### Scenario: Recovery does not mass re-probe
- **WHEN** a recovery scan re-discovers a large number of flagged, unchanged files
- **THEN** only the availability flags are cleared, without re-running file probes

#### Scenario: Flagged file changed while unavailable
- **WHEN** a re-discovered file that was flagged unavailable has changed size or modification time
- **THEN** the normal update path applies (re-probe, refresh metadata) and the source becomes available

### Requirement: Root health is tracked and observable
The system SHALL track per-root health derived from scan enumeration outcomes (ok versus degraded, with the time of the last successful scan), log health transitions, and expose the per-root health in the server status surface.

#### Scenario: Outage flips the root to degraded
- **WHEN** a scan fails to enumerate a library root
- **THEN** that root's health becomes degraded, the transition is logged, and the status surface shows the degraded state

#### Scenario: Recovery flips the root back to ok
- **WHEN** a subsequent scan enumerates the root without errors
- **THEN** the root's health returns to ok, the transition is logged, and the last successful scan time is updated

#### Scenario: Operator inspects status during an outage
- **WHEN** an operator queries the server status while a library root is unreachable
- **THEN** the status shows that root as degraded with the time of its last successful scan