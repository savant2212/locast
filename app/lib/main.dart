// locast android client shell: endpoint configuration, passkey auth and
// the playback surface (android-app tasks 1.x–3.x). The audio handler is
// initialised before runApp so the foreground media service (3.2) owns
// notification/lock-screen/Android Auto transport from the first frame.

import 'package:audio_service/audio_service.dart';
import 'package:material_ui/material_ui.dart';
import 'package:path_provider/path_provider.dart';
import 'package:permission_handler/permission_handler.dart';
import 'package:shared_preferences/shared_preferences.dart';

import 'src/auth/auth_service.dart';
import 'src/auth/passkey_provider.dart';
import 'src/config/endpoint.dart';
import 'src/net/locast_client.dart';
import 'src/net/session_store.dart';
import 'src/playback/audio_cache.dart';
import 'src/playback/audio_handler.dart';
import 'src/playback/engine.dart';
import 'src/playback/feedback.dart';
import 'src/playback/history.dart';
import 'src/playback/live.dart';
import 'src/playback/prefetch.dart';
import 'src/ui/auth_screen.dart';

/// Task 5.1: the per-device "offline fallback" setting key (default
/// on; 'false' disables it — every fallback trigger then halts
/// honestly with the cache/prefetch/pin paths still active).
const String _fallbackKey = 'flutter.playback.offline-fallback.v1';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  final prefs = await SharedPreferences.getInstance();
  // The stream surface is session-scoped: the native player attaches the
  // cookie explicitly (just_audio request headers; the PWA's <audio>
  // element carries the browser cookie automatically).
  final handler = await AudioService.init(
    builder: () => LocastAudioHandler(sessionCookieHeader: () {
      final endpoint = EndpointStore(prefs).load();
      if (endpoint == null) return null;
      final session =
          SessionStore(SharedPreferencesStore(prefs)).sessionFor(endpoint);
      return session == null
          ? null
          : '${SessionStore.cookieName}=$session';
    }),
    config: const AudioServiceConfig(
      androidNotificationChannelId: 'so.savant.locast.playback',
      androidNotificationChannelName: 'Playback',
      androidStopForegroundOnPause: false,
    ),
  );
  runApp(LocastApp(handler: handler));
}

class LocastApp extends StatelessWidget {
  final LocastAudioHandler handler;

  const LocastApp({super.key, required this.handler});

  @override
  Widget build(BuildContext context) {
    return MaterialApp(
      title: 'locast',
      theme: ThemeData(
        colorScheme: ColorScheme.fromSeed(seedColor: Colors.teal),
        useMaterial3: true,
      ),
      home: AppRoot(handler: handler),
    );
  }
}

class AppRoot extends StatefulWidget {
  final LocastAudioHandler handler;

  const AppRoot({super.key, required this.handler});

  @override
  State<AppRoot> createState() => _AppRootState();
}

class _AppRootState extends State<AppRoot> {
  Endpoint? _endpoint;
  bool _loaded = false;
  SessionUser? _user;
  bool _sessionChecked = false;

  @override
  void initState() {
    super.initState();
    _load();
    _authAvailability();
  }

  /// Drill observability for task 2.1: the provider-availability path on
  /// the real device (spec scenario "Passkey provider unavailable" is the
  /// false branch).
  Future<void> _authAvailability() async {
    try {
      final available = await MethodChannelPasskeyProvider().isAvailable();
      debugPrint('passkey provider available: $available');
    } catch (err) {
      debugPrint('passkey provider check failed: $err');
    }
  }

  Future<void> _load() async {
    final prefs = await SharedPreferences.getInstance();
    final endpoint = EndpointStore(prefs).load();
    if (!mounted) return;
    setState(() {
      _endpoint = endpoint;
      _loaded = true;
    });
    if (endpoint == null) {
      setState(() => _sessionChecked = true);
    } else {
      _sessionCheck(endpoint);
    }
  }

  /// The persisted session cookie decides between the auth screen and
  /// the signed-in home (sessions terminate with the server).
  Future<void> _sessionCheck(Endpoint endpoint) async {
    final prefs = await SharedPreferences.getInstance();
    final client =
        LocastClient(endpoint, SessionStore(SharedPreferencesStore(prefs)));
    SessionUser? user;
    try {
      user = await client.checkSession();
    } on LocastException {
      user = null; // offline or failing server: the auth screen explains.
    } finally {
      client.dispose();
    }
    if (!mounted) return;
    setState(() {
      _user = user;
      _sessionChecked = true;
    });
  }

  @override
  Widget build(BuildContext context) {
    if (!_loaded) {
      return const Scaffold(body: Center(child: CircularProgressIndicator()));
    }
    final endpoint = _endpoint;
    if (endpoint == null) {
      return EndpointSetupScreen(
        onSaved: (saved) => setState(() => _endpoint = saved),
      );
    }
    if (!_sessionChecked) {
      return const Scaffold(body: Center(child: CircularProgressIndicator()));
    }
    final user = _user;
    if (user == null) {
      final prefs = SharedPreferences.getInstance();
      return FutureBuilder<SharedPreferences>(
        future: prefs,
        builder: (context, snapshot) {
          if (!snapshot.hasData) {
            return const Scaffold(
                body: Center(child: CircularProgressIndicator()));
          }
          final store = SessionStore(SharedPreferencesStore(snapshot.data!));
          return AuthScreen(
            auth: AuthService(
              client: LocastClient(endpoint, store),
              provider: MethodChannelPasskeyProvider(),
              sessions: store,
            ),
            onSignedIn: (signedIn) => setState(() => _user = signedIn),
          );
        },
      );
    }
    return HomeScreen(
      endpoint: endpoint,
      user: user,
      handler: widget.handler,
      onChangeServer: () {
        Navigator.of(context).push(MaterialPageRoute<void>(
          builder: (_) => EndpointSetupScreen(
            initial: endpoint.baseUrl,
            onSaved: (saved) => setState(() => _endpoint = saved),
          ),
        ));
      },
      onSignedOut: () async {
        // Session termination: server destroys the row, the local
        // session cookie goes with it, the remembered login stays for
        // the zero-typing assertion on next sign-in.
        final prefs = await SharedPreferences.getInstance();
        final store = SessionStore(SharedPreferencesStore(prefs));
        final client = LocastClient(endpoint, store);
        try {
          await AuthService(
            client: client,
            provider: MethodChannelPasskeyProvider(),
            sessions: store,
          ).logout();
        } finally {
          client.dispose();
        }
        if (!mounted) return;
        setState(() => _user = null);
      },
    );
  }
}

/// First-launch (or change-server) endpoint prompt: the spec requires a
/// configured endpoint before authentication.
class EndpointSetupScreen extends StatefulWidget {
  final String? initial;
  final ValueChanged<Endpoint>? onSaved;

  const EndpointSetupScreen({super.key, this.initial, this.onSaved});

  @override
  State<EndpointSetupScreen> createState() => _EndpointSetupScreenState();
}

class _EndpointSetupScreenState extends State<EndpointSetupScreen> {
  late final TextEditingController _controller =
      TextEditingController(text: widget.initial ?? '');
  String? _error;
  bool _busy = false;

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  Future<void> _save() async {
    final endpoint = Endpoint.tryParse(_controller.text);
    if (endpoint == null) {
      debugPrint('endpoint setup: invalid input "${_controller.text}"');
      setState(() => _error =
          'Enter the full URL of your locast server, e.g. '
          'https://locast.example.org');
      return;
    }
    setState(() {
      _error = null;
      _busy = true;
    });
    final prefs = await SharedPreferences.getInstance();
    await EndpointStore(prefs).save(endpoint);
    debugPrint('endpoint setup: saved ${endpoint.baseUrl}');
    if (!mounted) return;
    widget.onSaved?.call(endpoint);
    Navigator.of(context).pop();
  }

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      appBar: AppBar(title: const Text('locast')),
      body: Padding(
        padding: const EdgeInsets.all(24),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            const SizedBox(height: 24),
            Text(
              'Connect to your locast server',
              style: Theme.of(context).textTheme.headlineSmall,
            ),
            const SizedBox(height: 8),
            const Text(
              'Self-hosted instances have their own address. '
              'HTTPS keeps full certificate validation.',
            ),
            const SizedBox(height: 16),
            TextField(
              controller: _controller,
              keyboardType: TextInputType.url,
              autofillHints: const [AutofillHints.url],
              decoration: InputDecoration(
                labelText: 'Server URL',
                hintText: 'https://locast.example.org',
                errorText: _error,
              ),
              onSubmitted: (_) => _save(),
            ),
            const SizedBox(height: 16),
            FilledButton(
              onPressed: _busy ? null : _save,
              child: Text(_busy ? 'Saving…' : 'Save'),
            ),
          ],
        ),
      ),
    );
  }
}

/// `m:ss` for the transport position readout.
String fmtMs(int ms) {
  if (ms < 0) return '0:00';
  final total = ms ~/ 1000;
  return '${total ~/ 60}:${(total % 60).toString().padLeft(2, '0')}';
}

/// Player home (android-app task 3.1): the now-playing card and transport
/// controls over the queue engine, plus the endpoint/logout actions. The
/// engine owns queue head-following, completion, skip/feedback and the
/// quality ladder; this screen only renders and forwards taps.
class HomeScreen extends StatefulWidget {
  final Endpoint endpoint;
  final SessionUser user;
  final LocastAudioHandler handler;
  final VoidCallback onChangeServer;
  final VoidCallback onSignedOut;

  const HomeScreen({
    super.key,
    required this.endpoint,
    required this.user,
    required this.handler,
    required this.onChangeServer,
    required this.onSignedOut,
  });

  @override
  State<HomeScreen> createState() => _HomeScreenState();
}

class _HomeScreenState extends State<HomeScreen> {
  PlayerEngine? _engine;
  StreamProber? _prober;
  LocastClient? _client;
  AudioCache? _cache;
  PrefetchDriver? _prefetcher;
  KeyValueStore? _kv;

  @override
  void initState() {
    super.initState();
    _init();
  }

  Future<void> _init() async {
    final prefs = await SharedPreferences.getInstance();
    if (!mounted) return;
    final kv = SharedPreferencesStore(prefs);
    final store = SessionStore(kv);
    final client = LocastClient(widget.endpoint, store);
    final prober = StreamProber(widget.endpoint, store, kv);
    final api = LocastQueueApi(client);
    // Task 4.1: the cache is keyed by (endpoint, user) on
    // app-specific storage; prefetch downloads the next 5 upcoming at
    // the selected quality, best-effort.
    final support = await getApplicationSupportDirectory();
    final cache =
        AudioCache.create(support, widget.endpoint.baseUrl, widget.user.userId);
    final prefetcher = PrefetchDriver(
      cache: cache,
      download: (trackId, quality) =>
          client.downloadUri(streamUri(widget.endpoint, trackId, quality)),
      fetchMeta: (trackId) async {
        final detail = await api.trackMeta(trackId);
        return detail == null
            ? null
            : (
                title: detail.title,
                artist: detail.artist,
                album: detail.album,
              );
      },
    );
    final engine = PlayerEngine(
      api: api,
      audio: widget.handler,
      pending: PendingFeedbackStore(kv),
      history: PlayHistory.load(kv),
      prober: prober,
      cache: cache,
      prefetcher: prefetcher,
    );
    // Task 5.1: the per-device offline-fallback toggle (default on).
    engine.fallbackEnabled = kv.get(_fallbackKey) != 'false';
    _kv = kv;
    widget.handler.attach(engine);
    setState(() {
      _engine = engine;
      _prober = prober;
      _client = client;
      _cache = cache;
      _prefetcher = prefetcher;
    });
    // API 33+ hides the foreground service's notification without the
    // runtime permission; playback itself does not depend on it.
    final notification = await Permission.notification.request();
    debugPrint('playback: notification permission $notification');
    await _guard(() => engine.refresh());
  }

  @override
  void dispose() {
    _engine?.dispose();
    _prober?.dispose();
    _client?.dispose();
    super.dispose();
  }

  /// Transport/queue calls converge failures honestly in the engine; an
  /// auth-kind failure means the session is gone — hand back to auth.
  Future<void> _guard(Future<void> Function() action) async {
    try {
      await action();
    } on LocastException catch (err) {
      debugPrint('playback: ${err.message}');
      if (err.kind == LocastErrorKind.auth && mounted) {
        widget.onSignedOut();
      }
    } catch (err) {
      debugPrint('playback: $err');
    }
  }

  Future<void> _showCachePanel() async {
    final cache = _cache;
    final engine = _engine;
    final kv = _kv;
    if (cache == null || engine == null || kv == null) return;
    await showModalBottomSheet<void>(
      context: context,
      isScrollControlled: true,
      builder: (_) => _CacheSheet(
        cache: cache,
        quotaHit: _prefetcher?.quotaHit == true,
        fallbackEnabled: engine.fallbackEnabled,
        onFallbackChanged: (enabled) async {
          engine.fallbackEnabled = enabled;
          await kv.set(_fallbackKey, enabled.toString());
        },
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    final engine = _engine;
    if (engine == null) {
      return const Scaffold(body: Center(child: CircularProgressIndicator()));
    }
    return Scaffold(
      appBar: AppBar(
        title: const Text('locast'),
        actions: [
          IconButton(
            icon: const Icon(Icons.settings),
            onPressed: widget.onChangeServer,
            tooltip: 'Change server',
          ),
        ],
      ),
      body: ListenableBuilder(
        listenable: engine,
        builder: (context, _) {
          final current = engine.current;
          final duration = engine.durationMs;
          final hasDuration = duration != null && duration > 0;
          final position = engine.positionMs.clamp(0, duration ?? 0);
          return Padding(
            padding: const EdgeInsets.all(24),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                Text('${widget.endpoint.baseUrl} · ${widget.user.login}'),
                const SizedBox(height: 16),
                Text(
                  current == null
                      ? 'Nothing playing'
                      : engine.meta?.title ?? current.trackId,
                  style: Theme.of(context).textTheme.headlineSmall,
                ),
                if (engine.meta != null &&
                    (engine.meta!.artist != null ||
                        engine.meta!.album != null))
                  Text([
                    engine.meta!.artist,
                    engine.meta!.album,
                  ].whereType<String>().join(' · ')),
                if (current != null && current.pickReason.isNotEmpty)
                  Padding(
                    padding: const EdgeInsets.only(top: 8),
                    child: Wrap(
                      spacing: 8,
                      children: [
                        for (final reason in current.pickReason)
                          Chip(label: Text(reason)),
                      ],
                    ),
                  ),
                const SizedBox(height: 16),
                if (hasDuration) ...[
                  LinearProgressIndicator(
                    value: position / duration,
                    minHeight: 4,
                  ),
                  const SizedBox(height: 4),
                  Text('${fmtMs(position)} / ${fmtMs(duration)}'),
                ],
                const SizedBox(height: 16),
                Row(
                  mainAxisAlignment: MainAxisAlignment.spaceEvenly,
                  children: [
                    IconButton(
                      icon: const Icon(Icons.skip_previous),
                      tooltip: 'Previous',
                      onPressed:
                          current == null ? null : () => _guard(engine.onPrevious),
                    ),
                    FilledButton(
                      onPressed: current == null ? null : () => _guard(engine.playPause),
                      child: Icon(
                        engine.playing ? Icons.pause : Icons.play_arrow,
                      ),
                    ),
                    IconButton(
                      icon: const Icon(Icons.skip_next),
                      tooltip: 'Skip',
                      onPressed: current == null ? null : () => _guard(engine.onSkip),
                    ),
                    IconButton(
                      icon: Icon(engine.liked
                          ? Icons.favorite
                          : Icons.favorite_border),
                      tooltip: 'Like',
                      onPressed:
                          current == null ? null : () => _guard(engine.toggleLike),
                    ),
                    IconButton(
                      icon: Icon(engine.disliked
                          ? Icons.thumb_down
                          : Icons.thumb_down_outlined),
                      tooltip: 'Dislike',
                      onPressed: current == null
                          ? null
                          : () => _guard(engine.toggleDislike),
                    ),
                  ],
                ),
                const SizedBox(height: 8),
                if (engine.offlineMode)
                  Padding(
                    padding: const EdgeInsets.only(bottom: 4),
                    child: Row(
                      mainAxisAlignment: MainAxisAlignment.center,
                      children: const [
                        Icon(Icons.cloud_off, size: 16),
                        SizedBox(width: 4),
                        Text('Offline'),
                      ],
                    ),
                  ),
                if (engine.status.isNotEmpty) Text(engine.status),
                const SizedBox(height: 8),
                Text('Queue depth: ${engine.queueDepth}'),
                TextButton(
                  onPressed: _showCachePanel,
                  child: const Text('Offline cache'),
                ),
                const Spacer(),
                Align(
                  alignment: Alignment.centerRight,
                  child: TextButton(
                    onPressed: widget.onSignedOut,
                    child: const Text('Log out'),
                  ),
                ),
              ],
            ),
          );
        },
      ),
    );
  }
}

/// Task 4.1 cache panel: what is cached (pin/unpin per track), the
/// per-device cap setting, and the honest storage warnings (Decision 7:
/// pinned tracks are never evicted — over-cap pinned state asks the
/// user to unpin).
class _CacheSheet extends StatefulWidget {
  final AudioCache cache;
  final bool quotaHit;

  /// Task 5.1: the per-device offline-fallback toggle (default on).
  final bool fallbackEnabled;
  final void Function(bool enabled)? onFallbackChanged;

  const _CacheSheet({
    required this.cache,
    required this.quotaHit,
    required this.fallbackEnabled,
    this.onFallbackChanged,
  });

  @override
  State<_CacheSheet> createState() => _CacheSheetState();
}

class _CacheSheetState extends State<_CacheSheet> {
  late Future<_CacheSnapshot> _snapshot = _load();
  late final TextEditingController _capController =
      TextEditingController(text: '');
  late bool _fallbackEnabled = widget.fallbackEnabled;

  Future<_CacheSnapshot> _load() async {
    final records = await widget.cache.listCached();
    final capMb = await widget.cache.getCapMb();
    final overCap = await widget.cache.pinnedOverCap();
    return _CacheSnapshot(records, capMb, overCap);
  }

  @override
  void dispose() {
    _capController.dispose();
    super.dispose();
  }

  Future<void> _applyCap() async {
    final mb = int.tryParse(_capController.text);
    if (mb == null) return;
    await widget.cache.setCapMb(mb);
    setState(() => _snapshot = _load());
  }

  @override
  Widget build(BuildContext context) {
    return Padding(
      padding: EdgeInsets.only(
        left: 24,
        right: 24,
        top: 24,
        bottom: MediaQuery.of(context).viewInsets.bottom + 24,
      ),
      child: FutureBuilder<_CacheSnapshot>(
        future: _snapshot,
        builder: (context, snap) {
          if (!snap.hasData) {
            return const Center(child: CircularProgressIndicator());
          }
          final data = snap.data!;
          final totalMb = data.records.fold<int>(
                  0, (sum, r) => sum + r.size) /
              (1024 * 1024);
          _capController.text = '${data.capMb}';
          return SingleChildScrollView(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              mainAxisSize: MainAxisSize.min,
              children: [
                Text('Offline cache',
                    style: Theme.of(context).textTheme.titleLarge),
                const SizedBox(height: 8),
                Text('${totalMb.toStringAsFixed(1)} MB of '
                    '${data.capMb} MB cap'),
                if (widget.quotaHit) ...[
                  const SizedBox(height: 8),
                  Text(
                    'Device storage critically low — free space or unpin '
                    'tracks to continue caching.',
                    style: TextStyle(color: Theme.of(context).colorScheme.error),
                  ),
                ],
                if (data.pinnedOverCap) ...[
                  const SizedBox(height: 8),
                  Text('Pinned tracks exceed the cap — unpin to reclaim '
                      'space (pinned tracks are never evicted).'),
                ],
                const SizedBox(height: 12),
                Row(
                  children: [
                    Expanded(
                      child: TextField(
                        controller: _capController,
                        keyboardType: TextInputType.number,
                        decoration: const InputDecoration(
                          labelText: 'Cache cap (MB)',
                          helperText: '100–2000, default 250',
                        ),
                      ),
                    ),
                    const SizedBox(width: 12),
                    FilledButton(
                      onPressed: _applyCap,
                      child: const Text('Set'),
                    ),
                  ],
                ),
                const SizedBox(height: 12),
                SwitchListTile(
                  contentPadding: EdgeInsets.zero,
                  title: const Text('Offline fallback'),
                  subtitle: const Text(
                      'Resume playback from cache when the server is '
                      'unreachable (default on; caching and pinning '
                      'work either way)'),
                  value: _fallbackEnabled,
                  onChanged: (v) {
                    setState(() => _fallbackEnabled = v);
                    widget.onFallbackChanged?.call(v);
                  },
                ),
                const SizedBox(height: 12),
                if (data.records.isEmpty)
                  const Text('Nothing cached yet — upcoming tracks are '
                      'prefetched automatically.')
                else
                  for (final rec in data.records)
                    ListTile(
                      contentPadding: EdgeInsets.zero,
                      title: Text(rec.title ?? rec.trackId),
                      subtitle: Text(rec.artist == null
                          ? '${rec.quality}kbps · '
                              '${(rec.size / (1024 * 1024)).toStringAsFixed(1)} MB'
                          : '${rec.artist} · ${rec.quality}kbps · '
                              '${(rec.size / (1024 * 1024)).toStringAsFixed(1)} MB'),
                      trailing: IconButton(
                        icon: Icon(rec.pinned
                            ? Icons.push_pin
                            : Icons.push_pin_outlined),
                        tooltip: rec.pinned ? 'Unpin' : 'Pin',
                        onPressed: () async {
                          await widget.cache.pin(rec.trackId, !rec.pinned);
                          if (!mounted) return;
                          setState(() => _snapshot = _load());
                        },
                      ),
                    ),
              ],
            ),
          );
        },
      ),
    );
  }
}

class _CacheSnapshot {
  final List<CacheRecord> records;
  final int capMb;
  final bool pinnedOverCap;

  const _CacheSnapshot(this.records, this.capMb, this.pinnedOverCap);
}