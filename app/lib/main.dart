// locast android client shell: endpoint configuration, passkey auth and
// the playback surface (android-app tasks 1.x–3.x). The audio handler is
// initialised before runApp so the foreground media service (3.2) owns
// notification/lock-screen/Android Auto transport from the first frame.

import 'package:audio_service/audio_service.dart';
import 'package:material_ui/material_ui.dart';
import 'package:permission_handler/permission_handler.dart';
import 'package:shared_preferences/shared_preferences.dart';

import 'src/auth/auth_service.dart';
import 'src/auth/passkey_provider.dart';
import 'src/config/endpoint.dart';
import 'src/net/locast_client.dart';
import 'src/net/session_store.dart';
import 'src/playback/audio_handler.dart';
import 'src/playback/engine.dart';
import 'src/playback/feedback.dart';
import 'src/playback/history.dart';
import 'src/playback/live.dart';
import 'src/ui/auth_screen.dart';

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
    final engine = PlayerEngine(
      api: LocastQueueApi(client),
      audio: widget.handler,
      pending: PendingFeedbackStore(kv),
      history: PlayHistory.load(kv),
      prober: prober,
    );
    widget.handler.attach(engine);
    setState(() {
      _engine = engine;
      _prober = prober;
      _client = client;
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
                if (engine.status.isNotEmpty) Text(engine.status),
                const SizedBox(height: 8),
                Text('Queue depth: ${engine.queueDepth}'),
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