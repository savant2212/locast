// Foreground media service handler (android-app task 3.2): the
// `audio_service` handler is the platform-facing side (notification,
// lock-screen controls, MediaSession for Android Auto) and doubles as
// the engine's [AudioBackend]. Transport commands from the system map
// onto the engine's queue semantics — "next" is the app's skip (a
// feedback event, not a local step), "previous" is the D4 rule.
//
// Audio focus: audio_session normalizes Android focus losses into
// pause/duck interruptions; [DuckPausePolicy] decides the response as
// pure logic (unit-tested), the handler executes the actions.

import 'dart:async';

import 'package:audio_service/audio_service.dart';
import 'package:audio_session/audio_session.dart';
import 'package:flutter/foundation.dart';
import 'package:just_audio/just_audio.dart';

import 'engine.dart';

/// What the platform focus layer asks us to do during an interruption.
enum FocusAction { duck, unduck, pause, resume, none }

/// Pure decision core for audio-focus interruptions (task 3.2 gate:
/// navigation voice ducks/resumes; other losses pause/resume).
///
/// - `duck` beginning ducks the volume; its end restores it.
/// - `pause` beginning pauses only if we are actually playing, and the
///   resume on the interruption's end only undoes *our* pause (a
///   user-paused player stays paused).
/// - Anything else (e.g. unknown/long losses) leaves the transport
///   alone: the honest state is the platform's.
class DuckPausePolicy {
  bool ducked = false;
  bool pausedByInterruption = false;

  List<FocusAction> handle({
    required bool begin,
    required AudioInterruptionType type,
    required bool playing,
  }) {
    switch (type) {
      case AudioInterruptionType.duck:
        if (begin) {
          if (ducked) return [FocusAction.none];
          ducked = true;
          return [FocusAction.duck];
        }
        if (!ducked) return [FocusAction.none];
        ducked = false;
        return [FocusAction.unduck];
      case AudioInterruptionType.pause:
        if (begin) {
          if (!playing || pausedByInterruption) return [FocusAction.none];
          pausedByInterruption = true;
          return [FocusAction.pause];
        }
        if (!pausedByInterruption) return [FocusAction.none];
        pausedByInterruption = false;
        return [FocusAction.resume];
      case AudioInterruptionType.unknown:
        return [FocusAction.none];
    }
  }

  /// Re-entry after the app itself stopped playback: the interruption
  /// bookkeeping must not resurrect a stopped transport.
  void reset() {
    ducked = false;
    pausedByInterruption = false;
  }
}

/// Cover Art Archive artwork for MediaSession metadata (ts/player.ts
/// `coverArtwork`): the enriched CAA image id when present, else the
/// release's front cover. No MB data → no artwork.
Uri? coverArtUri(TrackDetail? meta) {
  final mbid = meta?.releaseMbid;
  if (mbid == null) return null;
  final file = meta?.caaId != null ? '${meta!.caaId}-500.jpg' : 'front-500.jpg';
  return Uri.parse('https://coverartarchive.org/release/$mbid/$file');
}

class LocastAudioHandler extends BaseAudioHandler implements AudioBackend {
  final AudioPlayer _player = AudioPlayer(
    useProxyForRequestHeaders: false,
    userAgent: 'locast-android/1.0',
  );
  final String? Function()? sessionCookieHeader;
  final DuckPausePolicy policy = DuckPausePolicy();

  /// Re-entrancy guard: [stop] serves both the engine's AudioBackend
  /// contract and the system transport; [PlayerEngine.stopPlayback]
  /// calls back into it, and the guard breaks that echo.
  bool _stopping = false;

  PlayerEngine? engine;
  final List<StreamSubscription<dynamic>> _subs = [];

  void Function()? _onEnded;
  void Function()? _onStateChanged;

  LocastAudioHandler({this.sessionCookieHeader}) {
    _subs.add(_player.processingStateStream.listen((state) {
      if (state == ProcessingState.completed) _onEnded?.call();
      _syncState();
    }));
    _subs.add(_player.positionStream.listen((_) => _onStateChanged?.call()));
    unawaited(_setupFocus());
  }

  // ------------------------------------------------- audio focus (gate)

  Future<void> _setupFocus() async {
    try {
      final session = await AudioSession.instance;
      await session.configure(AudioSessionConfiguration(
        androidAudioAttributes: const AndroidAudioAttributes(
          usage: AndroidAudioUsage.media,
          contentType: AndroidAudioContentType.music,
        ),
        androidWillPauseWhenDucked: false,
      ));
      _subs.add(session.interruptionEventStream.listen((event) {
        for (final action in policy.handle(
          begin: event.begin,
          type: event.type,
          playing: _player.playing,
        )) {
          switch (action) {
            case FocusAction.duck:
              debugPrint('focus: ducking');
              unawaited(_player.setVolume(0.2));
            case FocusAction.unduck:
              debugPrint('focus: unducking');
              unawaited(_player.setVolume(1.0));
            case FocusAction.pause:
              debugPrint('focus: pausing for interruption');
              unawaited(_player.pause());
            case FocusAction.resume:
              debugPrint('focus: resuming after interruption');
              unawaited(_player.play());
            case FocusAction.none:
              break;
          }
        }
        _syncState();
      }));
      _subs.add(
          session.becomingNoisyEventStream.listen((_) => _player.pause()));
    } catch (err) {
      // Focus configuration is best-effort: playback must not depend on it.
      debugPrint('focus: session setup failed: $err');
    }
  }

  // ------------------------------------------------- AudioBackend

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
    policy.reset();
    _syncMediaItem();
    _syncState();
  }

  @override
  Future<void> playFile(String path) async {
    await _player.setFilePath(path);
    await _player.play();
    policy.reset();
    _syncMediaItem();
    _syncState();
  }

  @override
  Future<void> pause() async {
    await _player.pause();
    _syncState();
  }

  @override
  Future<void> resume() async {
    await _player.play();
    _syncState();
  }

  @override
  Future<void> seekTo(int positionMs) =>
      _player.seek(Duration(milliseconds: positionMs));

  @override
  Future<void> stop() async {
    if (_stopping) return;
    _stopping = true;
    try {
      policy.reset();
      await _player.stop();
      // A system-originated stop also ends the session; when the engine
      // called us it has already cleared its state, and the guard makes
      // the echo a no-op.
      engine?.stopPlayback();
    } finally {
      _stopping = false;
    }
    _syncState();
  }

  @override
  int get positionMs => _player.position.inMilliseconds;

  @override
  int? get durationMs => _player.duration?.inMilliseconds;

  @override
  bool get playing => _player.playing;

  // ------------------------------------------------- platform transport

  @override
  Future<void> play() => resume();

  /// System "next" is the app's skip: a feedback event the server turns
  /// into eviction + promotion + refill (ts/player.ts onSkip).
  @override
  Future<void> skipToNext() => engine?.onSkip() ?? Future.value();

  /// System "previous" is the D4 rule (restart under 10s, else detour).
  @override
  Future<void> skipToPrevious() => engine?.onPrevious() ?? Future.value();

  @override
  Future<void> seek(Duration position) => _player.seek(position);

  @override
  Future<void> onTaskRemoved() async {
    await stop();
    return super.onTaskRemoved();
  }

  // ------------------------------------------------- session sync

  /// Binds the queue engine after construction and keeps the session's
  /// metadata in step with it.
  void attach(PlayerEngine engine) {
    this.engine = engine;
    engine.addListener(syncFromEngine);
    syncFromEngine();
  }

  void syncFromEngine() {
    _syncMediaItem();
    _syncState();
  }

  void _syncMediaItem() {
    final current = engine?.current;
    if (current == null) {
      mediaItem.add(null);
      return;
    }
    final meta = engine?.meta;
    mediaItem.add(MediaItem(
      id: current.trackId,
      title: meta?.title ?? current.trackId,
      artist: meta?.artist,
      album: meta?.album,
      artUri: coverArtUri(meta),
    ));
  }

  void _syncState() {
    final playing = _player.playing;
    playbackState.add(PlaybackState(
      processingState: _mapProcessingState(_player.processingState),
      playing: playing,
      controls: [
        MediaControl.skipToPrevious,
        if (playing) MediaControl.pause else MediaControl.play,
        MediaControl.skipToNext,
      ],
      systemActions: const {MediaAction.seek},
      androidCompactActionIndices: const [0, 1, 2],
      updatePosition: _player.position,
      bufferedPosition: _player.bufferedPosition,
    ));
  }

  /// just_audio's state enum maps 1:1 onto the platform session's
  /// (audio_service adds an `error` state we never produce).
  static AudioProcessingState _mapProcessingState(ProcessingState state) {
    switch (state) {
      case ProcessingState.idle:
        return AudioProcessingState.idle;
      case ProcessingState.loading:
        return AudioProcessingState.loading;
      case ProcessingState.buffering:
        return AudioProcessingState.buffering;
      case ProcessingState.ready:
        return AudioProcessingState.ready;
      case ProcessingState.completed:
        return AudioProcessingState.completed;
    }
  }

  void dispose() {
    for (final sub in _subs) {
      sub.cancel();
    }
    _player.dispose();
  }
}