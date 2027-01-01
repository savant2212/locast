// The locast API client (android-app design D7): every API request goes
// to the configured endpoint with platform TLS validation and the
// persisted session cookie. Connection failures surface as typed
// LocastException values behind timeouts — a clear error, never a hang.

import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import '../config/endpoint.dart';
import 'session_store.dart';

enum LocastErrorKind { connection, server, auth }

class LocastException implements Exception {
  final LocastErrorKind kind;
  final String message;
  final int? status;

  LocastException(this.kind, this.message, {this.status});

  @override
  String toString() => message;
}

/// The session user from `GET /api/me` (ts/auth.ts `SessionUser`).
class SessionUser {
  final String login;
  final String role;
  final String userId;

  SessionUser(this.login, this.role, this.userId);

  factory SessionUser.fromJson(Map<String, dynamic> json) => SessionUser(
        json['login'] as String? ?? '',
        json['role'] as String? ?? '',
        json['userId'] as String? ?? '',
      );
}

/// Parses one `Set-Cookie` header for the session cookie. Returns
/// action `set` with the value, `clear` for an empty value or
/// `Max-Age=0`, or null when the header concerns another cookie.
({String action, String? value})? parseSessionCookie(String header) {
  final parts = header.split(';');
  final nameValue = parts.first.trim();
  final eq = nameValue.indexOf('=');
  if (eq < 0) return null;
  if (nameValue.substring(0, eq).trim() != SessionStore.cookieName) {
    return null;
  }
  final value = nameValue.substring(eq + 1).trim();
  final clears = value.isEmpty ||
      parts.skip(1).any((p) => p.trim().toLowerCase() == 'max-age=0');
  return clears
      ? (action: 'clear', value: null)
      : (action: 'set', value: value);
}

class LocastClient {
  final Endpoint endpoint;
  final SessionStore sessions;

  final Duration connectTimeout;
  final Duration requestTimeout;
  final HttpClient _http;

  LocastClient(
    this.endpoint,
    this.sessions, {
    this.connectTimeout = const Duration(seconds: 8),
    this.requestTimeout = const Duration(seconds: 12),
    HttpClient? httpClient,
  }) : _http = httpClient ?? HttpClient() {
    _http.connectionTimeout = connectTimeout;
  }

  void dispose() => _http.close(force: true);

  Uri _url(String path) => endpoint.url(path);

  Future<HttpClientResponse> _send(
    Future<HttpClientRequest> Function() open, {
    Map<String, dynamic>? body,
  }) async {
    final HttpClientRequest request;
    try {
      request = await open();
    } on TimeoutException {
      throw LocastException(
          LocastErrorKind.connection, 'timed out connecting to ${endpoint.baseUrl}');
    } on SocketException catch (err) {
      throw LocastException(LocastErrorKind.connection,
          'cannot reach ${endpoint.baseUrl}: ${err.message}');
    } on HttpException catch (err) {
      throw LocastException(LocastErrorKind.connection, err.message);
    }
    request.headers.set(HttpHeaders.acceptHeader, 'application/json');
    final session = sessions.sessionFor(endpoint);
    if (session != null) {
      request.headers
          .set('Cookie', '${SessionStore.cookieName}=$session');
    }
    if (body != null) {
      request.headers.contentType = ContentType.json;
      request.write(jsonEncode(body));
    }

    final HttpClientResponse response;
    try {
      response = await request.close().timeout(requestTimeout);
    } on TimeoutException {
      throw LocastException(LocastErrorKind.connection,
          'timed out waiting for ${endpoint.baseUrl}');
    } on SocketException catch (err) {
      throw LocastException(LocastErrorKind.connection,
          'connection lost: ${err.message}');
    }
    _captureCookies(response);
    return response;
  }

  void _captureCookies(HttpClientResponse response) {
    final headers =
        response.headers[HttpHeaders.setCookieHeader] ?? const <String>[];
    for (final header in headers) {
      final parsed = parseSessionCookie(header);
      if (parsed == null) continue;
      if (parsed.action == 'clear') {
        sessions.clearSession(endpoint);
      } else if (parsed.value != null && parsed.value!.isNotEmpty) {
        sessions.saveSession(endpoint, parsed.value!);
      }
    }
  }

  /// Whole-file GET with the session cookie (task 4.1 prefetch): the
  /// stream surface answers 200 with the full transcoded body.
  Future<Uint8List> downloadUri(Uri uri) async {
    final response = await _send(() => _http.getUrl(uri));
    if (response.statusCode != 200) {
      throw LocastException(
        LocastErrorKind.server,
        'download failed (${response.statusCode})',
        status: response.statusCode,
      );
    }
    final builder = BytesBuilder();
    await for (final chunk in response) {
      builder.add(chunk);
    }
    return builder.takeBytes();
  }

  /// `GET /healthz` — reachability without auth. Throws [LocastException]
  /// on connection failure; returns the HTTP status otherwise.
  Future<int> probe() async {
    final response = await _send(() => _http.getUrl(_url('/healthz')));
    await response.drain<void>();
    return response.statusCode;
  }

  /// `GET /api/me` — the session user, or null when unauthenticated
  /// (ts/auth.ts `checkSession`).
  Future<SessionUser?> checkSession() async {
    final response = await _send(() => _http.getUrl(_url('/api/me')));
    final body = await response.transform(utf8.decoder).join();
    if (response.statusCode == 401 || response.statusCode == 403) {
      return null;
    }
    _ensureOk(response.statusCode, body);
    return SessionUser.fromJson(jsonDecode(body) as Map<String, dynamic>);
  }

  Future<Map<String, dynamic>> getJson(String path) async {
    final response = await _send(() => _http.getUrl(_url(path)));
    final body = await response.transform(utf8.decoder).join();
    _ensureOk(response.statusCode, body);
    return jsonDecode(body) as Map<String, dynamic>;
  }

  Future<Map<String, dynamic>> postJson(
    String path, [
    Map<String, dynamic>? body,
  ]) async {
    final response = await _send(() => _http.postUrl(_url(path)), body: body);
    final text = await response.transform(utf8.decoder).join();
    _ensureOk(response.statusCode, text);
    return jsonDecode(text) as Map<String, dynamic>;
  }

  void _ensureOk(int status, String body) {
    if (status >= 200 && status < 300) return;
    if (status == 401 || status == 403) {
      // Auth rejections are the authentication flow's business, never the
      // offline fallback's (spec: "Session expiry is not offline").
      throw LocastException(LocastErrorKind.auth,
          'authentication required (HTTP $status)',
          status: status);
    }
    var message = 'server returned HTTP $status';
    try {
      final parsed = jsonDecode(body);
      if (parsed is Map<String, dynamic> && parsed['error'] is String) {
        message = parsed['error'] as String;
      }
    } on FormatException {
      // Non-JSON error body: keep the status message.
    }
    throw LocastException(LocastErrorKind.server, message, status: status);
  }
}