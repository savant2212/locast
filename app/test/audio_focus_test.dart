// Task 3.2 gates: audio-focus interruption policy and MediaSession
// artwork mapping as plain dart tests (the handler itself needs the
// platform; its transport wiring is covered by the device drill).

import 'package:audio_session/audio_session.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:locast/src/playback/audio_handler.dart';
import 'package:locast/src/playback/engine.dart';

void main() {
  group('DuckPausePolicy', () {
    test('duck begins ducks, ends restores', () {
      final p = DuckPausePolicy();
      expect(p.handle(begin: true, type: AudioInterruptionType.duck, playing: true),
          [FocusAction.duck]);
      expect(p.handle(begin: false, type: AudioInterruptionType.duck, playing: true),
          [FocusAction.unduck]);
    });

    test('repeated duck begin/end without state change is a no-op', () {
      final p = DuckPausePolicy();
      expect(p.handle(begin: true, type: AudioInterruptionType.duck, playing: true),
          [FocusAction.duck]);
      expect(p.handle(begin: true, type: AudioInterruptionType.duck, playing: true),
          [FocusAction.none]);
      expect(p.handle(begin: false, type: AudioInterruptionType.duck, playing: true),
          [FocusAction.unduck]);
      expect(p.handle(begin: false, type: AudioInterruptionType.duck, playing: true),
          [FocusAction.none]);
    });

    test('pause loss pauses only a playing transport', () {
      final p = DuckPausePolicy();
      expect(
          p.handle(
              begin: true,
              type: AudioInterruptionType.pause,
              playing: false),
          [FocusAction.none]);
      expect(
          p.handle(
              begin: true,
              type: AudioInterruptionType.pause,
              playing: true),
          [FocusAction.pause]);
    });

    test('interruption end resumes only our own pause', () {
      final p = DuckPausePolicy();
      // User had paused before the loss: the end must not resume.
      expect(
          p.handle(
              begin: false,
              type: AudioInterruptionType.pause,
              playing: false),
          [FocusAction.none]);
      p.handle(begin: true, type: AudioInterruptionType.pause, playing: true);
      expect(
          p.handle(
              begin: false,
              type: AudioInterruptionType.pause,
              playing: false),
          [FocusAction.resume]);
      // A second end without a new loss is a no-op.
      expect(
          p.handle(
              begin: false,
              type: AudioInterruptionType.pause,
              playing: false),
          [FocusAction.none]);
    });

    test('double pause loss does not double-pause', () {
      final p = DuckPausePolicy();
      expect(
          p.handle(
              begin: true,
              type: AudioInterruptionType.pause,
              playing: true),
          [FocusAction.pause]);
      expect(
          p.handle(
              begin: true,
              type: AudioInterruptionType.pause,
              playing: true),
          [FocusAction.none]);
    });

    test('unknown interruption type leaves the transport alone', () {
      final p = DuckPausePolicy();
      expect(
          p.handle(
              begin: true,
              type: AudioInterruptionType.unknown,
              playing: true),
          [FocusAction.none]);
      expect(
          p.handle(
              begin: false,
              type: AudioInterruptionType.unknown,
              playing: true),
          [FocusAction.none]);
    });

    test('reset drops bookkeeping so a later end cannot resurrect', () {
      final p = DuckPausePolicy();
      p.handle(begin: true, type: AudioInterruptionType.pause, playing: true);
      p.handle(begin: true, type: AudioInterruptionType.duck, playing: true);
      p.reset();
      expect(
          p.handle(
              begin: false,
              type: AudioInterruptionType.pause,
              playing: false),
          [FocusAction.none]);
      expect(
          p.handle(
              begin: false,
              type: AudioInterruptionType.duck,
              playing: true),
          [FocusAction.none]);
    });
  });

  group('coverArtUri', () {
    test('null meta or no release mbid → no artwork', () {
      expect(coverArtUri(null), isNull);
      expect(coverArtUri(TrackDetail(trackId: 't1')), isNull);
    });

    test('enriched caa id wins, else the front cover', () {
      expect(
          coverArtUri(TrackDetail(
              trackId: 't1', releaseMbid: 'mbid-1', caaId: 42)),
          Uri.parse('https://coverartarchive.org/release/mbid-1/42-500.jpg'));
      expect(
          coverArtUri(TrackDetail(trackId: 't1', releaseMbid: 'mbid-1')),
          Uri.parse('https://coverartarchive.org/release/mbid-1/front-500.jpg'));
    });
  });
}