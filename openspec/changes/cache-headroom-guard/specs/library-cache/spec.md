# library-cache Delta

## ADDED Requirements

### Requirement: Cache growth respects a disk free-space floor
The system SHALL keep a configurable free-space reserve on the cache directory's filesystem: when free space drops below the reserve, cache eviction SHALL run (with the existing ranked/LRU ordering and pin protection) until projected free space is back above the reserve, retried as cache activity continues. The reserve check SHALL apply even while a library root is degraded — a full disk endangers the database and the whole server, which outranks degraded-mode coverage.

#### Scenario: Nearly-full disk triggers eviction below the byte cap
- **WHEN** a transcode or fill completion leaves the cache filesystem's free space below the configured reserve
- **THEN** evictable artifacts are removed in ranked (or plain-LRU fallback) order until projected free space is above the reserve, and the byte cap remains unconsumed

#### Scenario: Reserve guard outranks the degraded freeze
- **WHEN** free space is below the reserve while a library root is degraded
- **THEN** the reserve guard still evicts unprotected artifacts (the freeze applies only to byte-watermark eviction)

#### Scenario: Pinned artifacts bound the guard
- **WHEN** every evictable artifact is pinned (live serve, in-flight job, or queue membership) and free space is still below the reserve
- **THEN** eviction is best-effort (evicting whatever is unpinned) and the check retries on the next cache activity rather than failing the request