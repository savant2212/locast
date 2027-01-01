# user-auth Specification

## Purpose

Provide admin-managed, multi-user access with passkey-only listener login and multi-factor admin authentication, so each listener has an authenticated, isolated personal radio profile.

## Requirements

### Requirement: Administrator manages user accounts and passkey enrollment
The system SHALL allow an administrator (via server-local CLI) to create and disable user accounts and issue single-use, time-limited passkey enrollment tokens, and SHALL NOT allow unauthenticated self-registration. Account creation and disabling are intentionally CLI-only; enrollment-token issuance is additionally offered in the authenticated admin web view, presented there as a copyable QR image; the authenticated admin web view otherwise remains limited to dedupe ambiguity review and catalog browse (design.md Decision 10). When the CLI issues an enrollment token it SHALL print the enrollment URL together with a terminal QR code encoding the same URL.

#### Scenario: Administrator creates an account and issues an enrollment token
- **WHEN** an administrator creates a new user account and issues a passkey enrollment token
- **THEN** the user can use that one-time token to register a passkey on their device

#### Scenario: Self-registration is not available
- **WHEN** an unauthenticated person attempts to register an account without an administrator-issued enrollment token
- **THEN** the system rejects the attempt

#### Scenario: Enrollment token is single-use and expires
- **WHEN** a user attempts to register a passkey with an already-used or expired enrollment token
- **THEN** the system rejects the registration

#### Scenario: Disabled account cannot authenticate
- **WHEN** an administrator disables an existing user account
- **THEN** that account can no longer register passkeys or establish a new authenticated session

#### Scenario: Disabling revokes existing sessions immediately
- **WHEN** an administrator disables an existing user account while that user holds active sessions
- **THEN** all of that user's existing sessions are revoked immediately and requests carrying old sessions are rejected

#### Scenario: Issued enrollment token is printed as a scannable QR code
- **WHEN** the administrator CLI issues a passkey enrollment token
- **THEN** it prints the enrollment URL as text together with a terminal QR code encoding the same URL

#### Scenario: Admin web issues an enrollment token as a copyable QR image
- **WHEN** an authenticated administrator issues an enrollment token from the admin web view
- **THEN** the view shows the token's enrollment QR as an image that can be copied, alongside the enrollment URL

### Requirement: Regular users authenticate with passkeys only
The system SHALL require a regular user to authenticate with a WebAuthn passkey before accessing personal playback, preferences, or feedback features, and SHALL NOT offer password login for regular users. The system SHALL identify the asserting user via a per-device remembered login scoped to that user's credentials (`allowCredentials`), with typed login as the fallback on devices without a remembered login, and SHALL return indistinguishable errors for unknown logins or failed assertions.

#### Scenario: Valid passkey assertion creates a session
- **WHEN** a user completes a WebAuthn passkey assertion
- **THEN** the system verifies the assertion and establishes an authenticated session for that user

#### Scenario: Enrollment ends in a session
- **WHEN** a user completes passkey creation with a valid enrollment token
- **THEN** the system establishes an authenticated session for that user on that device and stores a remembered login for subsequent assertions

#### Scenario: Remembered login enables zero-typing assertion
- **WHEN** a device with a remembered login requests login
- **THEN** the system issues assertion options scoped to that user's credentials and completes with a single passkey assertion

#### Scenario: Typed login fallback on an unknown device
- **WHEN** a device without a remembered login requests login
- **THEN** the user enters their login and the system issues assertion options scoped to that user's credentials

#### Scenario: Unknown login or failed assertion is indistinguishable
- **WHEN** a login does not exist or a passkey assertion fails verification
- **THEN** the system returns an error that does not reveal which case occurred, under the configured auth rate limit

#### Scenario: Invalid passkey assertion or password login is rejected
- **WHEN** a user submits an invalid passkey assertion or attempts password login as a regular user
- **THEN** the system denies access and does not establish a session

#### Scenario: User manages multiple passkeys
- **WHEN** a user registers an additional passkey (e.g. backup device) or an administrator/user revokes a lost passkey
- **THEN** the system stores/revokes that credential for the user without changing the user's preferences or queue

### Requirement: Administrator authenticates with passkey, password, and TOTP
The system SHALL require the administrator account to authenticate with all three factors (passkey assertion, password, and valid TOTP code) to access the admin web view, and SHALL NOT grant admin access with any subset alone.

#### Scenario: All three admin factors succeed
- **WHEN** an administrator provides a valid passkey assertion, password, and TOTP code
- **THEN** the system establishes an admin session with access to administrative functions

#### Scenario: Missing or invalid admin factor is rejected
- **WHEN** an administrator omits or fails any of passkey, password, or TOTP
- **THEN** the system denies admin access

#### Scenario: Bootstrap admin sets up password, TOTP, and passkey
- **WHEN** the bootstrap admin initializes the service
- **THEN** the system requires setting a password, enrolling a TOTP authenticator app, and registering an admin passkey before admin web access is enabled

### Requirement: User data and playback state are isolated
The system SHALL scope preferences, feedback, playback history, and queue state to the authenticated user.

#### Scenario: Feedback affects only the acting user
- **WHEN** an authenticated user records feedback on a track
- **THEN** only that user's preferences and future sequencing are affected

#### Scenario: Users receive distinct queues
- **WHEN** two different users request playback
- **THEN** the system produces and maintains independent queues for each user

### Requirement: Server accepts configured native app origins for passkey ceremonies
The system SHALL validate the clientDataJSON origin of passkey registration and login ceremonies against the configured web origins, and SHALL additionally accept explicitly configured native app facet origins (for example `android:apk-key-hash:<base64url(signing-cert SHA-256)>`), so a companion native client can complete ceremonies whose origin is an operating-system app identifier rather than a web origin. Web origin validation SHALL be unchanged: origins that are neither configured web origins nor configured native facet origins SHALL be rejected.

#### Scenario: Native facet origin accepted when configured
- **WHEN** a native client completes a passkey ceremony whose clientDataJSON origin exactly matches a configured native facet origin
- **THEN** the credential is verified with the usual checks (challenge, RP ID hash, user presence/verification) and the ceremony completes

#### Scenario: Unconfigured facet origin rejected
- **WHEN** a ceremony presents an origin that is neither a configured web origin nor a configured native facet origin
- **THEN** the system rejects the credential

#### Scenario: Web origin validation unchanged
- **WHEN** a browser client presents the configured https origin
- **THEN** validation behaves exactly as before this requirement existed
