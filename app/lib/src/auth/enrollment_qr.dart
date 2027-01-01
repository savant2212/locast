// Enrollment QR parsing (enrollment-qr design D6): pure logic so the
// security-relevant checks — scheme, `/enroll` path, token param, host
// match — are unit-testable without a camera. A QR minted by another
// server is rejected outright: its token would not verify here, and
// failing at scan time never spends the single-use token against the
// wrong server.

enum EnrollmentQrRejection { notEnrollmentUrl, hostMismatch, missingToken }

class EnrollmentQr {
  final String token;
  final String host;

  EnrollmentQr({required this.token, required this.host});
}

class EnrollmentQrScan {
  final EnrollmentQr? qr;
  final EnrollmentQrRejection? rejection;
  final String? scannedHost;

  EnrollmentQrScan(this.qr, this.rejection, this.scannedHost);
}

EnrollmentQrScan parseEnrollmentQr(String raw, String rpId) {
  final trimmed = raw.trim();
  final uri = Uri.tryParse(trimmed);
  if (uri == null || (uri.scheme != 'http' && uri.scheme != 'https')) {
    return EnrollmentQrScan(
        null, EnrollmentQrRejection.notEnrollmentUrl, null);
  }
  if (uri.path != '/enroll') {
    return EnrollmentQrScan(
        null, EnrollmentQrRejection.notEnrollmentUrl, uri.host);
  }
  final token = uri.queryParameters['token'];
  if (token == null || token.isEmpty) {
    return EnrollmentQrScan(
        null, EnrollmentQrRejection.missingToken, uri.host);
  }
  if (uri.host.toLowerCase() != rpId.toLowerCase()) {
    return EnrollmentQrScan(
        null, EnrollmentQrRejection.hostMismatch, uri.host);
  }
  return EnrollmentQrScan(
      EnrollmentQr(token: token, host: uri.host), null, uri.host);
}