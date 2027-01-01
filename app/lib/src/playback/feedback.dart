// Feedback events + the pending mirror (android-app task 3.1; pinned
// Decision 14 payload, ts/player.ts `sendFeedback`/`postFeedbackEvent`).
//
// The payload is pinned server-side: client event UUID + epoch-ms client
// timestamp + the queue entry's `pickReason` set. Events are mirrored
// into the pending store **before** sending: if the request fails the
// event survives for later sync (task 5.1 flushes the mirror); the
// server dedupes by client UUID, so replays are idempotent.

import 'dart:convert';
import 'dart:math';

import '../net/session_store.dart';

/// One pinned feedback event (Decision 14). `type` is one of `like`,
/// `like_removed`, `dislike`, `dislike_removed`, `skip`, `partial`.
class FeedbackEvent {
  final String eventId;
  final int clientTimestamp;
  final String trackId;
  final String type;
  final int? listenedPositionMs;
  final int? durationMs;
  final List<String> pickReason;

  FeedbackEvent({
    required this.eventId,
    required this.clientTimestamp,
    required this.trackId,
    required this.type,
    this.listenedPositionMs,
    this.durationMs,
    this.pickReason = const [],
  });

  Map<String, dynamic> toJson() => {
        'eventId': eventId,
        'clientTimestamp': clientTimestamp,
        'trackId': trackId,
        'type': type,
        'listenedPositionMs': listenedPositionMs,
        'durationMs': durationMs,
        'pickReason': pickReason,
      };

  factory FeedbackEvent.fromJson(Map<String, dynamic> json) => FeedbackEvent(
        eventId: json['eventId'] as String? ?? '',
        clientTimestamp: (json['clientTimestamp'] as num?)?.toInt() ?? 0,
        trackId: json['trackId'] as String? ?? '',
        type: json['type'] as String? ?? '',
        listenedPositionMs: (json['listenedPositionMs'] as num?)?.toInt(),
        durationMs: (json['durationMs'] as num?)?.toInt(),
        pickReason: (json['pickReason'] as List<dynamic>? ?? const [])
            .map((e) => e.toString())
            .toList(),
      );
}

/// UUID v4 from secure randomness (the PWA uses crypto.randomUUID; the
/// server treats the value as an opaque dedupe key in UUID shape).
String newEventId() {
  final random = Random.secure();
  final bytes = List<int>.generate(16, (_) => random.nextInt(256));
  bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
  bytes[8] = (bytes[8] & 0x3f) | 0x80; // variant 1
  String hex(int b) => b.toRadixString(16).padLeft(2, '0');
  final h = bytes.map(hex).join();
  return '${h.substring(0, 8)}-${h.substring(8, 12)}-${h.substring(12, 16)}'
      '-${h.substring(16, 20)}-${h.substring(20)}';
}

/// The pending-feedback mirror: a durable list of [FeedbackEvent] waiting
/// for a successful send or the recovery flush (task 5.1). Mirrored
/// before every send so a failed request never loses the event.
class PendingFeedbackStore {
  static const _key = 'flutter.playback.pending.v1';

  final KeyValueStore _store;

  PendingFeedbackStore(this._store);

  List<FeedbackEvent> list() {
    final raw = _store.get(_key);
    if (raw == null) return [];
    try {
      final parsed = jsonDecode(raw);
      if (parsed is! List) return [];
      return parsed
          .whereType<Map<String, dynamic>>()
          .map(FeedbackEvent.fromJson)
          .toList();
    } on FormatException {
      return [];
    }
  }

  Future<void> add(FeedbackEvent event) async {
    final events = list()..add(event);
    await _store.set(_key, jsonEncode(events.map((e) => e.toJson()).toList()));
  }

  /// Ack cleanup: drops the event with this UUID (best-effort; the server
  /// dedupes by UUID so a late replay never double-counts).
  Future<void> remove(String eventId) async {
    final events = list()..removeWhere((e) => e.eventId == eventId);
    await _store.set(_key, jsonEncode(events.map((e) => e.toJson()).toList()));
  }

  Future<void> clear() => _store.remove(_key);
}