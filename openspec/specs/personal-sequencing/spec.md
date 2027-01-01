# personal-sequencing Specification

## Purpose

Generate a continuous, per-user "personal radio" queue by selecting tracks from the shared catalog using that user's feedback and available metadata.

## Requirements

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

### Requirement: Sequencer produces a continuous personal queue
The system SHALL maintain an auto-refilled, per-user queue of upcoming tracks so playback can continue without manual selection.

#### Scenario: Queue advances after a track ends
- **WHEN** the current track finishes playing for a user
- **THEN** the next track is available from that user's queue and the queue is replenished

#### Scenario: Next track is available on request
- **WHEN** an authenticated user requests the next track
- **THEN** the system returns the next track for that user's queue

#### Scenario: Advance from a second device does not double-advance
- **WHEN** a second device submits a queue advance for a track that is no longer the now-playing track
- **THEN** the system rejects the stale advance and the device refetches the current queue

### Requirement: Selection favors user preferences and avoids recent repeats
The system SHALL select tracks using the user's recorded feedback and available track metadata (such as artist, album, genre, and year), and SHALL avoid recently played tracks within a user's session/history window.

#### Scenario: Positive feedback influences selection
- **WHEN** a user has liked tracks with certain metadata characteristics
- **THEN** future selections for that user favor tracks with similar characteristics over unpreferred tracks

#### Scenario: Early skip reduces selection
- **WHEN** a user skips a track early (before a configured listen threshold)
- **THEN** the sequencer records a negative preference signal for that user and reduces how often similar tracks are chosen

#### Scenario: Skip streak signals context change
- **WHEN** a user performs several consecutive early skips
- **THEN** the system treats that burst as a search for a different context (does not apply a strong per-track negative penalty to those streak-skipped tracks) and shifts subsequent selections away from the dominant characteristics of the skipped burst

#### Scenario: Implicit negative signal decays over time
- **WHEN** a track received only implicit negative feedback (such as early skips) and the user did not explicitly dislike it
- **THEN** the negative influence decays over time so the track may be selected again later

#### Scenario: Explicit dislike suppresses selection until cleared
- **WHEN** a user explicitly marks a track as disliked
- **THEN** the sequencer strongly suppresses that track (and similar tracks per policy) until the dislike is removed

#### Scenario: Recently played track is not repeated immediately
- **WHEN** a track has recently been played for a user
- **THEN** the sequencer does not select that track again until the recent-repeat window has passed

### Requirement: Per-genre inclination balances the feed with a non-zero floor for every genre
The system SHALL maintain a per-user inclination metric per genre from feedback and play history, allocate a majority of selection probability according to that inclination while reserving a uniform non-zero probability floor for every genre in the catalog (including untagged tracks), and SHALL NOT fully block any genre via dislikes, skips, or context shifts.

#### Scenario: Favorite genres receive a larger share of the feed
- **WHEN** a user has consistently liked tracks in certain genres
- **THEN** those genres receive a larger share of selected tracks than genres with negative or neutral inclination, while selection remains balanced

#### Scenario: Every genre retains non-zero selection probability
- **WHEN** a genre has strong negative inclination or many disliked tracks
- **THEN** that genre still has a non-zero probability of being selected (tracks explicitly disliked remain excluded, but other tracks of that genre remain eligible)

#### Scenario: Context shift and dislikes never zero out a genre
- **WHEN** a skip streak triggers a context shift away from certain genres or a user dislikes tracks in a genre
- **THEN** those genres' preference weight is reduced while their guaranteed floor probability is preserved

#### Scenario: Untagged tracks remain selectable
- **WHEN** catalog tracks have no genre tag
- **THEN** they are grouped in an unknown bucket that receives the same non-zero floor guarantee

### Requirement: Discovery slots diversify the feed with new and underexplored artists
The system SHALL reserve a non-zero share of picks for discovery tracks from unexplored artists, rediscovered artists, and recently added library tracks, SHALL NOT allow a small group of artists to dominate a user's long-term feed, and SHALL exclude discovery skips from skip-streak context-shift triggers.

#### Scenario: Discovery picks surface new bands
- **WHEN** the sequencer fills a user's queue over multiple picks
- **THEN** a non-zero share of picks draws from unexplored, rediscovered, or newly added artists, weighted toward the user's favorite genres so new bands in preferred genres are surfaced

#### Scenario: Discovery rate stays bounded but never zero
- **WHEN** discovery picks are consistently early-skipped or consistently liked/completed
- **THEN** the discovery share adapts within configured lower and upper bounds and never drops to zero

#### Scenario: Artist diversity is preserved over the long term
- **WHEN** a user's favorite artists would otherwise dominate many consecutive or recent picks
- **THEN** short-term cooldowns and a soft long-term artist share cap reduce the score of over-represented artists so other artists remain selectable

#### Scenario: Skipping discovery tracks does not trigger a context shift
- **WHEN** a user early-skips several consecutive discovery picks
- **THEN** those skips do not trigger a skip-streak context shift away from the user's established preferences

### Requirement: New users receive a playable default sequence
The system SHALL provide a playable queue for a user with no feedback history.

#### Scenario: Cold start user requests playback
- **WHEN** a user with no recorded feedback starts playback
- **THEN** the system returns a queue selected from the catalog using default criteria without requiring prior feedback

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
