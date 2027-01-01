// Production playback wiring (android-app task 3.1): the engine's
// interfaces bound to the real server client, the platform audio player
// and the throughput prober. Task 3.2 moves the audio surface behind
// `audio_service` (foreground media service) without touching the
// engine.

import 'dart:async';
import 'dart:io';

import 'package:just_audio/just_audio.dart';

import '../config/endpoint.dart';
import '../net/locast_client.dart';
import '../net/session_store.dart';
import 'engine.dart';
import 'feedback.dart';
import 'quality.dart';

/// The stream URL with its query attached **as a query** (never inside
/// the path: `Uri.replace(path:)` percent-encodes a literal `?`).
Uri streamUri(Endpoint endpoint, String trackId, int qualityKbps) =>
    endpoint.uri.replace(
      path: '/api/stream/$trackId',
      queryParameters: {'quality': '$qualityKbps'},
    );

class LocastQueueApi implements QueueApi {
  final LocastClient client;

  LocastQueueApi(this.client);

  @override
  Future<QueueResponse> fetchQueue() async {
    final json = await client.getJson('/api/me/queue');
    return QueueResponse.fromJson(json);
  }

  @override
  Future<AdvanceResult> advance(
      String trackId, String eventId, int clientTimestamp) async {
    try {
      final json = await client.postJson('/api/me/queue/advance', {
        'eventId': eventId,
        'clientTimestamp': clientTimestamp,
        'trackId': trackId,
      });
      final np = json['nowPlaying'];
      return AdvanceResult(
        nowPlaying: np is Map<String, dynamic> ? np['trackId'] as String? : null,
      );
    } on LocastException catch (err) {
      if (err.status == 409) return AdvanceResult(stale: true);
      rethrow;
    }
  }

  @override
  Future<void> postFeedback(FeedbackEvent event) =>
      client.postJson('/api/me/feedback', event.toJson());

  @override
  Future<TrackDetail?> trackMeta(String trackId) async {
    try {
      final json = await client.getJson('/api/catalog/tracks/$trackId');
      return TrackDetail.fromJson(json);
    } on LocastException {
      return null; // metadata is best-effort
    }
  }

  @override
  String streamUrl(String trackId, int qualityKbps) => streamUri(
          client.endpoint, trackId, qualityKbps)
      .toString();
}

class JustAudioBackend implements AudioBackend {
  /// The stream surface is session-scoped: the PWA's `<audio>` element
  /// carries the browser cookie automatically, the native player must
  /// attach it explicitly (just_audio forwards request headers; on
  /// Android with the proxy off they go straight through ExoPlayer).
  final String? Function()? sessionCookieHeader;
  final AudioPlayer _player = AudioPlayer(
    useProxyForRequestHeaders: false,
    userAgent: 'locast-android/1.0',
  );
  final List<StreamSubscription<dynamic>> _subs = [];

  void Function()? _onEnded;
  void Function()? _onStateChanged;

  JustAudioBackend({this.sessionCookieHeader}) {
    _subs.add(_player.processingStateStream.listen((state) {
      if (state == ProcessingState.completed) _onEnded?.call();
    }));
    _subs.add(_player.positionStream.listen((_) => _onStateChanged?.call()));
  }

  @override
  set onEnded(void Function() handler) => _onEnded = handler;

  @override
  set onStateChanged(void Function() handler) => _onStateChanged = handler;

  @override
  Future<void> playUrl(String url) async {
    final cookie = sessionCookieHeader?.call();
    await _player.setUrl(
      url,
      headers: cookie == null ? null : {'Cookie': cookie},
    );
    await _player.play();
  }

  @override
  Future<void> pause() => _player.pause();

  @override
  Future<void> resume() => _player.play();

  @override
  Future<void> seekTo(int positionMs) =>
      _player.seek(Duration(milliseconds: positionMs));

  @override
  Future<void> stop() => _player.stop();

  @override
  int get positionMs => _player.position.inMilliseconds;

  @override
  int? get durationMs => _player.duration?.inMilliseconds;

  @override
  bool get playing => _player.playing;

  void dispose() {
    for (final sub in _subs) {
      sub.cancel();
    }
    _player.dispose();
  }
}

/// Range-fetches the head of the stream the player is about to request
/// (ts/player.ts `probeThroughput`): same URL + quality, so the server's
/// single-flight cache joins both onto one transcode. A timeout/abort
/// still yields a valid (slow) rate sample — exactly the scarcity signal
/// the ladder needs. The EWMA + persistence live here (Decision 5).
class StreamProber implements ThroughputProber {
  static const int probeBytes = 256 * 1024;
  static const Duration probeTimeout = Duration(seconds: 4);
  static const String _measuredKey = 'flutter.playback.measured.v1';

  final Endpoint endpoint;
  final SessionStore sessions;
  final KeyValueStore _store;
  final HttpClient _http = HttpClient();

  double? _bps;
  void Function(double bps)? _onMeasured;

  StreamProber(this.endpoint, this.sessions, this._store) {
    final raw = _store.get(_measuredKey);
    final parsed = raw == null ? null : double.tryParse(raw);
    if (parsed != null && parsed.isFinite && parsed > 0) _bps = parsed;
  }

  @override
  double? get measuredBps => _bps;

  @override
  set onMeasured(void Function(double bps) handler) => _onMeasured = handler;

  @override
  void probe(String trackId, int qualityKbps) {
    unawaited(_probe(trackId, qualityKbps));
  }

  Future<void> _probe(String trackId, int qualityKbps) async {
    var received = 0;
    final watch = Stopwatch()..start();
    try {
      final request = await _http
          .getUrl(streamUri(endpoint, trackId, qualityKbps))
          .timeout(probeTimeout);
      request.headers.set(HttpHeaders.rangeHeader, 'bytes=0-${probeBytes - 1}');
      final session = sessions.sessionFor(endpoint);
      if (session != null) {
        request.headers
            .set('Cookie', '${SessionStore.cookieName}=$session');
      }
      final response = await request.close().timeout(probeTimeout);
      await for (final chunk in response) {
        received += chunk.length;
        if (received >= probeBytes) break;
      }
    } catch (_) {
      /* abort/network: partial bytes still measure the rate */
    }
    watch.stop();
    if (received > 0 && watch.elapsedMilliseconds > 0) {
      final sample = received / watch.elapsedMilliseconds * 1000;
      _bps = updateMeasured(_bps, sample);
      if (_bps != null) {
        await _store.set(_measuredKey, _bps.toString());
        _onMeasured?.call(_bps!);
      }
    }
  }

  void dispose() => _http.close(force: true);
}