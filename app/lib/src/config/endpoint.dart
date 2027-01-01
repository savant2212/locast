// Server endpoint configuration (android-app design D7): the URL of the
// user's self-hosted locast instance. The PWA's same-origin assumption
// does not exist natively, so the endpoint is explicit — and personal
// state is keyed by it (spec: "Personal state is endpoint-scoped").

import 'package:shared_preferences/shared_preferences.dart';

/// A parsed, normalized locast server endpoint: an origin only
/// (scheme + host + optional port). The app appends API paths itself.
class Endpoint {
  final Uri uri;

  const Endpoint(this.uri);

  /// Normalized origin string, e.g. `https://locast.example.org:8443`.
  String get baseUrl => uri.toString();

  Uri url(String path) => uri.replace(path: path);

  /// Parses raw user input; returns null when it is not a usable origin.
  ///
  /// An explicit `http://` or `https://` scheme is required — silent
  /// scheme guessing would misconfigure LAN-vs-TLS instances — and paths,
  /// queries, and fragments are rejected. Default ports are dropped.
  static Endpoint? tryParse(String raw) {
    final trimmed = raw.trim();
    if (trimmed.isEmpty) return null;
    final uri = Uri.tryParse(trimmed);
    if (uri == null) return null;
    if (uri.scheme != 'http' && uri.scheme != 'https') return null;
    if (uri.host.isEmpty) return null;
    if (uri.hasQuery || uri.hasFragment) return null;
    if (uri.path != '' && uri.path != '/') return null;
    final defaultPort = uri.scheme == 'https' ? 443 : 80;
    final port = uri.hasPort ? uri.port : defaultPort;
    return Endpoint(Uri(
      scheme: uri.scheme,
      host: uri.host.toLowerCase(),
      port: port == defaultPort ? null : port,
    ));
  }
}

/// The persisted endpoint (shared_preferences). Absent = first launch:
/// the app prompts for one before authentication (spec scenario
/// "First-launch configuration").
class EndpointStore {
  static const _key = 'server_endpoint';

  final SharedPreferences _prefs;

  EndpointStore(this._prefs);

  Endpoint? load() {
    final raw = _prefs.getString(_key);
    return raw == null ? null : Endpoint.tryParse(raw);
  }

  Future<void> save(Endpoint endpoint) =>
      _prefs.setString(_key, endpoint.baseUrl);
}