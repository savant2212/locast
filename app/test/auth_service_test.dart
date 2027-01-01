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
  Map<String, dynamic>? lastGetOptions;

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
  Future<Map<String, dynamic>> get(Map<String, dynamic> options) async {
    lastGetOptions = options;
    if (failWith != null) throw failWith!;
    return create(options);
  }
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

  group('AuthService.login / logout', () {
    late HttpServer server;
    late Endpoint endpoint;
    late bool seenLogout;
    late bool failVerify;

    setUp(() async {
      seenLogout = false;
      failVerify = false;
      server = await HttpServer.bind(InternetAddress.loopbackIPv4, 0);
      endpoint = Endpoint(Uri.parse('http://127.0.0.1:${server.port}'));
      server.listen((request) async {
        final path = request.uri.path;
        if (path == '/api/auth/webauthn/login/options') {
          request.response.statusCode = 200;
          request.response.write(jsonEncode({
            'publicKey': {
              'challenge': 'ch',
              'allowCredentials': [
                {'id': 'cred1', 'type': 'public-key'},
              ],
            },
            'ceremonyId': 'cer-2',
          }));
        } else if (path == '/api/auth/webauthn/login/verify') {
          if (failVerify) {
            request.response.statusCode = 400;
            request.response.write(jsonEncode({'error': 'login failed'}));
          } else {
            request.response.headers
                .add('Set-Cookie', 'locast_session=s2; Path=/; HttpOnly');
            request.response.statusCode = 200;
            request.response.write(jsonEncode({'login': 'ana'}));
          }
        } else if (path == '/api/me') {
          final cookie = request.headers.value('cookie') ?? '';
          if (cookie.contains('locast_session=s2')) {
            request.response.statusCode = 200;
            request.response.write(
                jsonEncode({'login': 'ana', 'role': 'user', 'userId': 'u1'}));
          } else {
            request.response.statusCode = 401;
          }
        } else if (path == '/api/auth/logout') {
          seenLogout = true;
          request.response.statusCode = 200;
          request.response.write(jsonEncode({'ok': true}));
        } else {
          request.response.statusCode = 404;
        }
        await request.response.close();
      });
    });

    tearDown(() async => server.close(force: true));

    test('zero-typing login: assertion shaped, session + remembered kept',
        () async {
      final prefs = InMemoryKeyValueStore();
      final store = SessionStore(prefs);
      final client = LocastClient(endpoint, store);
      final provider = _FakeProvider();
      final service =
          AuthService(client: client, provider: provider, sessions: store);
      await store.rememberLogin(endpoint, 'ana');

      final user = await service.login('ana');

      expect(user.login, 'ana');
      expect(provider.lastGetOptions!['challenge'], 'ch');
      // rpId injection: the native app states the endpoint host where
      // a browser derives it from the page origin.
      expect(provider.lastGetOptions!['rpId'], '127.0.0.1');
      expect(store.sessionFor(endpoint), 's2');
      expect(store.rememberedLogin(endpoint), 'ana');
      client.dispose();
    });

    test('logout terminates the session and keeps the remembered login',
        () async {
      final prefs = InMemoryKeyValueStore();
      final store = SessionStore(prefs);
      final client = LocastClient(endpoint, store);
      final service = AuthService(
          client: client, provider: _FakeProvider(), sessions: store);
      await store.saveSession(endpoint, 's2');
      await store.rememberLogin(endpoint, 'ana');

      await service.logout();

      expect(seenLogout, isTrue);
      expect(store.sessionFor(endpoint), isNull);
      expect(store.rememberedLogin(endpoint), 'ana');
      client.dispose();
    });

    test('verify failure surfaces the server message verbatim', () async {
      // Indistinguishable baseline: the client adds no case-specific
      // information — the server's uniform error travels as-is (the
      // server-side uniformity itself is covered by the user-auth
      // suite: unknown login / disabled / bad assertion all answer
      // the same).
      failVerify = true;
      final prefs = InMemoryKeyValueStore();
      final store = SessionStore(prefs);
      final client = LocastClient(endpoint, store);
      final service = AuthService(
          client: client, provider: _FakeProvider(), sessions: store);

      await expectLater(
        service.login('ana'),
        throwsA(isA<LocastException>().having(
            (e) => e.message, 'message', 'login failed')),
      );
      expect(store.sessionFor(endpoint), isNull);
      client.dispose();
    });
  });
}