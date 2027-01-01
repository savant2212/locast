// Enrollment orchestration (android-app spec "Android client
// authenticates with passkeys", scenario "Enrollment with a token"):
// admin token -> registration options (the options fetch consumes the
// single-use token) -> platform creation ceremony -> verify (the server
// establishes the session) -> remembered login + session user.
//
// Ceremony mechanics live behind [PasskeyProvider]; the wire contract is
// the standard webauthn-rs flow (ts/enroll.ts reference).

import 'dart:convert';

import 'package:flutter/foundation.dart';

import '../net/locast_client.dart';
import '../net/session_store.dart';
import 'passkey_provider.dart';

class AuthService {
  final LocastClient client;
  final PasskeyProvider provider;
  final SessionStore sessions;

  AuthService({
    required this.client,
    required this.provider,
    required this.sessions,
  });

  /// Browsers derive the relying party from the page origin; the native
  /// app states the configured endpoint's host.
  String get rpId => client.endpoint.uri.host;

  Future<SessionUser> enroll(String token) async {
    debugPrint('enroll: requesting registration options');
    final options = await client.postJson(
      '/api/auth/webauthn/register/options',
      {'token': token},
    );
    final publicKey = options['publicKey'];
    final ceremonyId = options['ceremonyId'];
    if (publicKey is! Map || ceremonyId is! String) {
      throw LocastException(
          LocastErrorKind.server, 'malformed enrollment options');
    }
    final payload = await provider.create(shapeCreateOptions(
      Map<String, dynamic>.from(publicKey),
      rpId,
    ));
    // Telemetry: the origin the provider stamped into the signed
    // clientDataJSON. Native flows carry app facet origins
    // (android:apk-key-hash:<hash>), never web origins (design D12) —
    // the server must allow the configured facet alongside the web
    // origin, and this line proves what the device actually sent.
    final clientData = (payload['response'] as Map?)?['clientDataJSON'];
    if (clientData is String) {
      try {
        final padded = clientData +
            '=' * ((4 - clientData.length % 4) % 4);
        final decoded =
            jsonDecode(utf8.decode(base64Url.decode(padded))) as Map;
        debugPrint('enroll: clientDataJSON origin: ${decoded['origin']}');
      } catch (_) {
        debugPrint('enroll: clientDataJSON not decodable for telemetry');
      }
    }
    debugPrint('enroll: ceremony completed, verifying');
    final verified = await client.postJson(
      '/api/auth/webauthn/register/verify',
      {'ceremonyId': ceremonyId, 'credential': payload},
    );
    final user = await client.checkSession();
    if (user == null) {
      throw LocastException(
          LocastErrorKind.auth, 'session cookie was not established');
    }
    // The verify response names the enrolled login (ts/enroll.ts);
    // fall back to the session user.
    final login = verified['login'];
    await sessions.rememberLogin(
      client.endpoint,
      login is String && login.isNotEmpty ? login : user.login,
    );
    debugPrint('enroll: session established for ${user.login}');
    return user;
  }
}