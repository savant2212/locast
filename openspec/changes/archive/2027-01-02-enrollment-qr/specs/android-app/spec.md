# Spec Delta

## ADDED Requirements

### Requirement: Android client enrolls by scanning the enrollment QR code
The Android client SHALL offer to capture the enrollment token by scanning the QR code the administrator CLI prints (the enrollment URL), SHALL parse the scanned URL and use its token for the passkey creation ceremony, and SHALL reject a QR whose enrollment URL host does not match the configured server endpoint with a clear error instead of spending the token against the wrong server. When camera access is unavailable or denied, the client SHALL surface a clear state and keep manual token entry available.

#### Scenario: Scanned enrollment URL fills the token
- **WHEN** the user scans a QR encoding the enrollment URL of the configured server
- **THEN** the token field is filled from the URL and the user proceeds with the creation ceremony explicitly

#### Scenario: QR from a different server is rejected
- **WHEN** the scanned enrollment URL's host differs from the configured endpoint
- **THEN** the client reports the mismatch and does not use the token

#### Scenario: Camera unavailable keeps manual entry
- **WHEN** camera access is denied or no camera is present
- **THEN** the client explains the state and manual token entry remains available