import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:locast/src/auth/passkey_provider.dart';

void main() {
  group('option shaping', () {
    test('login options get rpId from the endpoint host', () {
      final shaped =
          shapeLoginOptions({'challenge': 'abc'}, 'locast.savant.so');
      expect(shaped['rpId'], 'locast.savant.so');
      expect(shaped['challenge'], 'abc');
    });

    test('login options keep a server-provided rpId', () {
      final shaped =
          shapeLoginOptions({'rpId': 'other.example'}, 'locast.savant.so');
      expect(shaped['rpId'], 'other.example');
    });

    test('create options get rp when missing and rp.id when absent', () {
      final shaped =
          shapeCreateOptions({'challenge': 'x'}, 'locast.savant.so');
      expect(shaped['rp'], {'id': 'locast.savant.so', 'name': 'locast'});
      final withRp =
          shapeCreateOptions({'rp': {'name': 'locast'}}, 'locast.savant.so');
      expect((withRp['rp'] as Map)['id'], 'locast.savant.so');
    });
  });

  group('PasskeyCeremonyException.fromPlatform', () {
    test('maps channel codes to failures', () {
      expect(
        PasskeyCeremonyException.fromPlatform(
                PlatformException(code: 'cancelled'))
            .failure,
        PasskeyCeremonyFailure.cancelled,
      );
      expect(
        PasskeyCeremonyException.fromPlatform(
                PlatformException(code: 'unavailable'))
            .failure,
        PasskeyCeremonyFailure.unavailable,
      );
      expect(
        PasskeyCeremonyException.fromPlatform(
                PlatformException(code: 'ceremony-failed'))
            .failure,
        PasskeyCeremonyFailure.failed,
      );
      expect(
        PasskeyCeremonyException.fromPlatform(
                PlatformException(code: 'weird'))
            .failure,
        PasskeyCeremonyFailure.failed,
      );
    });
  });
}