# Spec Delta

## MODIFIED Requirements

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