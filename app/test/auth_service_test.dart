import 'dart:convert';
import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:locast/src/auth/auth_service.dart';
import 'package:locast/src/auth/passkey_provider.dart';
import 'package:locast/src/config/endpoint.dart';
import 'package:locast/src/net/locast_client.dart';
import 'package:locast/src/net/session_store.dart';

class _FakeProvider implements PasskeyProvider {
  _FakeProvider({this.failWith});

  final Object? failWith;
  Map<String, dynamic>? lastCreateOptions;

  @override
  Future<bool> isAvailable() async => true;

  @override
  Future<Map<String, dynamic>> create(Map<String, dynamic> options) async {
    lastCreateOptions = options;
    if (failWith != null) throw failWith!;
    return const {
      'id': 'cred1',
      'type': 'public-key',
      'response': {'clientDataJSON': 'cdj', 'attestationObject': 'ao'},
    };
  }

  @override
  Future<Map<String, dynamic>> get(Map<String, dynamic> options) async =>
      create({});
}

void main() {
  group('AuthService.enroll', () {
    late HttpServer server;
    late Endpoint endpoint;
    late String? seenToken;
    late Map<String, dynamic>? seenCredential;

    setUp(() async {
      seenToken = null;
      seenCredential = null;
      server = await HttpServer.bind(InternetAddress.loopbackIPv4, 0);
      endpoint = Endpoint(Uri.parse('http://127.0.0.1:${server.port}'));
      server.listen((request) async {
        final path = request.uri.path;
        if (path == '/api/auth/webauthn/register/options') {
          final body = jsonDecode(
                  await utf8.decoder.bind(request).join())
              as Map<String, dynamic>;
          seenToken = body['token'] as String?;
          request.response.statusCode = 200;
          request.response.write(jsonEncode({
            'publicKey': {
              'challenge': 'ch',
              'rp': {
                'id': '127.0.0.1',
                'name': 'locast',
              },
              'user': {
                'id': 'u',
                'name': 'ana',
                'displayName': 'ana',
              },
            },
            'ceremonyId': 'cer-1',
          }));
        } else if (path == '/api/auth/webauthn/register/verify') {
          final body = jsonDecode(
                  await utf8.decoder.bind(request).join())
              as Map<String, dynamic>;
          seenCredential =
              Map<String, dynamic>.from(body['credential'] as Map);
          request.response.headers
              .add('Set-Cookie', 'locast_session=s1; Path=/; HttpOnly');
          request.response.statusCode = 200;
          request.response.write(jsonEncode({'login': 'ana'}));
        } else if (path == '/api/me') {
          final cookie = request.headers.value('cookie') ?? '';
          if (cookie.contains('locast_session=s1')) {
            request.response.statusCode = 200;
            request.response.write(
                jsonEncode({'login': 'ana', 'role': 'user', 'userId': 'u1'}));
          } else {
            request.response.statusCode = 401;
          }
        } else {
          request.response.statusCode = 404;
        }
        await request.response.close();
      });
    });

    tearDown(() async => server.close(force: true));

    test('enrolls: token consumed, ceremony shaped, session + remembered',
        () async {
      final prefs = InMemoryKeyValueStore();
      final store = SessionStore(prefs);
      final client = LocastClient(endpoint, store);
      final provider = _FakeProvider();
      final service =
          AuthService(client: client, provider: provider, sessions: store);

      final user = await service.enroll('tok-1');

      expect(user.login, 'ana');
      expect(seenToken, 'tok-1');
      expect(seenCredential!['id'], 'cred1');
      expect(provider.lastCreateOptions!['challenge'], 'ch');
      expect(store.rememberedLogin(endpoint), 'ana');
      expect(store.sessionFor(endpoint), 's1');
      client.dispose();
    });

    test('ceremony cancellation propagates as a ceremony exception',
        () async {
      final prefs = InMemoryKeyValueStore();
      final store = SessionStore(prefs);
      final client = LocastClient(endpoint, store);
      final service = AuthService(
        client: client,
        provider:
            _FakeProvider(failWith: PasskeyCeremonyException(
                PasskeyCeremonyFailure.cancelled)),
        sessions: store,
      );
      await expectLater(
          service.enroll('tok-1'), throwsA(isA<PasskeyCeremonyException>()));
      client.dispose();
    });
  });
}