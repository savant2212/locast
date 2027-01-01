import 'package:flutter_test/flutter_test.dart';
import 'package:locast/src/config/endpoint.dart';

void main() {
  group('Endpoint.tryParse', () {
    test('accepts and normalizes an https origin', () {
      final endpoint = Endpoint.tryParse('  https://Locast.Example.org/ ')!;
      expect(endpoint.baseUrl, 'https://locast.example.org');
    });

    test('keeps non-default ports', () {
      expect(Endpoint.tryParse('http://192.168.1.20:18099')!.baseUrl,
          'http://192.168.1.20:18099');
      expect(Endpoint.tryParse('https://x.org:8443')!.baseUrl,
          'https://x.org:8443');
    });

    test('drops default ports', () {
      expect(Endpoint.tryParse('https://x.org:443')!.baseUrl, 'https://x.org');
      expect(Endpoint.tryParse('http://x.org:80')!.baseUrl, 'http://x.org');
    });

    test('rejects unusable origins', () {
      expect(Endpoint.tryParse('locast.example.org'), isNull);
      expect(Endpoint.tryParse('https://'), isNull);
      expect(Endpoint.tryParse('ftp://x.org'), isNull);
      expect(Endpoint.tryParse('https://x.org/api'), isNull);
      expect(Endpoint.tryParse('https://x.org/?a=1'), isNull);
      expect(Endpoint.tryParse('https://x.org/#f'), isNull);
      expect(Endpoint.tryParse('   '), isNull);
    });
  });
}