# Spec Delta

## ADDED Requirements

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