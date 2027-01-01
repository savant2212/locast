import 'package:flutter_test/flutter_test.dart';
import 'package:locast/src/auth/enrollment_qr.dart';

void main() {
  group('parseEnrollmentQr', () {
    const rpId = 'locast.savant.so';

    test('accepts the enrollment URL of the configured server', () {
      final scan = parseEnrollmentQr(
          'https://locast.savant.so/enroll?token=abc123', rpId);
      expect(scan.rejection, isNull);
      expect(scan.qr!.token, 'abc123');
      expect(scan.qr!.host, 'locast.savant.so');
    });

    test('trims surrounding whitespace', () {
      final scan = parseEnrollmentQr(
          '  https://locast.savant.so/enroll?token=t  ', rpId);
      expect(scan.qr!.token, 't');
    });

    test('rejects a host mismatch without spending the token', () {
      final scan =
          parseEnrollmentQr('https://other.example/enroll?token=t', rpId);
      expect(scan.rejection, EnrollmentQrRejection.hostMismatch);
      expect(scan.qr, isNull);
      expect(scan.scannedHost, 'other.example');
    });

    test('rejects non-enrollment URLs', () {
      expect(
        parseEnrollmentQr('https://locast.savant.so/something', rpId)
            .rejection,
        EnrollmentQrRejection.notEnrollmentUrl,
      );
      expect(parseEnrollmentQr('not a url', rpId).rejection,
          EnrollmentQrRejection.notEnrollmentUrl);
      expect(
        parseEnrollmentQr('ftp://locast.savant.so/enroll?token=t', rpId)
            .rejection,
        EnrollmentQrRejection.notEnrollmentUrl,
      );
    });

    test('rejects an enrollment URL without a token', () {
      expect(
        parseEnrollmentQr('https://locast.savant.so/enroll', rpId).rejection,
        EnrollmentQrRejection.missingToken,
      );
    });
  });
}