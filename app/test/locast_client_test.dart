import 'dart:convert';
import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:locast/src/config/endpoint.dart';
import 'package:locast/src/net/locast_client.dart';
import 'package:locast/src/net/session_store.dart';

// No TestWidgetsFlutterBinding here on purpose: it overrides HttpClient
// globally (every request would return 400). The client talks to a real
// loopback HttpServer, so the store is the in-memory KeyValueStore.

void main() {
  group('parseSessionCookie', () {
    test('captures the session value', () {
      final parsed =
          parseSessionCookie('locast_session=abc123; Path=/; HttpOnly');
      expect(parsed!.action, 'set');
      expect(parsed.value, 'abc123');
    });

    test('clears on Max-Age=0', () {
      final parsed = parseSessionCookie('locast_session=; Path=/; Max-Age=0');
      expect(parsed!.action, 'clear');
      expect(parsed.value, isNull);
    });

    test('ignores other cookies', () {
      expect(parseSessionCookie('other=1'), isNull);
    });
  });

  group('LocastClient', () {
    late HttpServer server;
    late Endpoint endpoint;
    late SessionStore sessions;

    setUp(() async {
      server = await HttpServer.bind(InternetAddress.loopbackIPv4, 0);
      endpoint = Endpoint(Uri.parse('http://127.0.0.1:${server.port}'));
      sessions = SessionStore(InMemoryKeyValueStore());
    });

    tearDown(() async {
      await server.close(force: true);
    });

    test('probe reports reachability', () async {
      server.listen((request) async {
        request.response.statusCode = 200;
        await request.response.close();
      });
      final client = LocastClient(endpoint, sessions);
      expect(await client.probe(), 200);
      client.dispose();
    });

    test('connection failures are typed and never hang', () async {
      var stall = false;
      server.listen((request) async {
        if (stall) {
          await Future<void>.delayed(const Duration(seconds: 5));
        }
        request.response.statusCode = 200;
        await request.response.close();
      });
      stall = true;
      final client = LocastClient(
        endpoint,
        sessions,
        requestTimeout: const Duration(milliseconds: 300),
      );
      await expectLater(
        client.probe(),
        throwsA(isA<LocastException>().having(
            (e) => e.kind, 'kind', LocastErrorKind.connection)),
      );
      client.dispose();
    });

    test('checkSession: null when unauthenticated, user when signed in',
        () async {
      var signedIn = false;
      server.listen((request) async {
        if (request.uri.path == '/api/me' && signedIn) {
          request.response.statusCode = 200;
          request.response.write(
              jsonEncode({'login': 'ana', 'role': 'user', 'userId': 'u1'}));
        } else {
          request.response.statusCode = 401;
        }
        await request.response.close();
      });
      final client = LocastClient(endpoint, sessions);
      expect(await client.checkSession(), isNull);
      signedIn = true;
      final user = await client.checkSession();
      expect(user?.login, 'ana');
      client.dispose();
    });

    test('session cookie from a response is persisted per endpoint',
        () async {
      server.listen((request) async {
        request.response.headers
            .add('Set-Cookie', 'locast_session=s3cret; Path=/; HttpOnly');
        request.response.statusCode = 200;
        await request.response.close();
      });
      final client = LocastClient(endpoint, sessions);
      await client.probe();
      expect(sessions.sessionFor(endpoint), 's3cret');
      // A different endpoint never sees it.
      final other = Endpoint(Uri.parse('http://127.0.0.1:1'));
      expect(sessions.sessionFor(other), isNull);
      client.dispose();
    });
  });
}