// Per-endpoint session persistence (android-app design D7). The server
// session cookie (`locast_session`, HttpOnly) carries no client-side
// expiry, so the app persists the value and re-attaches it per request —
// the native equivalent of the PWA's browser cookie persistence. Keyed by
// endpoint: a session from one instance is never sent to another (spec
// scenario "Personal state is endpoint-scoped").

import 'package:shared_preferences/shared_preferences.dart';

import '../config/endpoint.dart';

/// Minimal key-value persistence contract so tests run without platform
/// channels (and without TestWidgetsFlutterBinding's HttpClient override).
abstract interface class KeyValueStore {
  String? get(String key);

  Future<void> set(String key, String value);

  Future<void> remove(String key);
}

/// In-memory [KeyValueStore] for tests.
class InMemoryKeyValueStore implements KeyValueStore {
  final Map<String, String> _values = {};

  @override
  String? get(String key) => _values[key];

  @override
  Future<void> set(String key, String value) async => _values[key] = value;

  @override
  Future<void> remove(String key) async => _values.remove(key);
}

/// [KeyValueStore] backed by shared_preferences.
class SharedPreferencesStore implements KeyValueStore {
  final SharedPreferences _prefs;

  SharedPreferencesStore(this._prefs);

  @override
  String? get(String key) => _prefs.getString(key);

  @override
  Future<void> set(String key, String value) => _prefs.setString(key, value);

  @override
  Future<void> remove(String key) => _prefs.remove(key);
}

class SessionStore {
  /// Cookie name from the server (src/session.rs `COOKIE_NAME`).
  static const cookieName = 'locast_session';

  final KeyValueStore _store;

  SessionStore(this._store);

  String _key(Endpoint endpoint) => 'session:${endpoint.baseUrl}';

  String? sessionFor(Endpoint endpoint) => _store.get(_key(endpoint));

  Future<void> saveSession(Endpoint endpoint, String value) =>
      _store.set(_key(endpoint), value);

  Future<void> clearSession(Endpoint endpoint) =>
      _store.remove(_key(endpoint));

  // Remembered login (ts/auth.ts Decision 8): a convenience hint for
  // zero-typing assertions, not a credential — kept on logout.
  String _loginKey(Endpoint endpoint) => 'login:${endpoint.baseUrl}';

  String? rememberedLogin(Endpoint endpoint) => _store.get(_loginKey(endpoint));

  Future<void> rememberLogin(Endpoint endpoint, String login) =>
      _store.set(_loginKey(endpoint), login);

  Future<void> clearRememberedLogin(Endpoint endpoint) =>
      _store.remove(_loginKey(endpoint));
}