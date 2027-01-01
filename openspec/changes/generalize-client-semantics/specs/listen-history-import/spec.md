# Spec Delta

## ADDED Requirements

### Requirement: Users import their own ListenBrainz export
The system SHALL provide an authenticated client action for a user to upload a ListenBrainz export ZIP and SHALL scope the imported data strictly to the authenticated session user, ignoring any username or user ID contained in the archive. The administrator SHALL NOT have an import endpoint for another user's history.

#### Scenario: User uploads an export
- **WHEN** an authenticated user selects and uploads a ListenBrainz export ZIP from the client
- **THEN** the system imports the listens into that user's private history and reports a summary of imported, library-matched, and taste-only listens

#### Scenario: Archive identity cannot override session identity
- **WHEN** an uploaded archive's `user.json` names a different user than the authenticated session
- **THEN** the system still attributes all imported listens to the authenticated session user

#### Scenario: Re-uploading the same export is idempotent
- **WHEN** a user uploads the same ListenBrainz export more than once
- **THEN** listens are deduplicated by `(listened_at, recording_msid)` and no duplicate signal is created

## REMOVED Requirements

### Requirement: Users import their own ListenBrainz export from the PWA
Reason: renamed to "Users import their own ListenBrainz export" (implementation-neutral); semantics unchanged.