// Play history for the `previoustrack` rule (android-app task 3.1/3.2;
// ts/player.ts HISTORY stack, design D4). Tracks that became
// now-playing, most recent last — the history the previous rule walks.
// Queue-driven loads extend the history; detours (playing a history
// item) do not.
//
// The recent-play mirror used by offline selection (ts `recordPlay`)
// lands with task 4.1; this stack is the transport-facing history.

import 'dart:convert';

import '../net/session_store.dart';

const int historyCap = 20;

class PlayHistory {
  static const _key = 'flutter.playback.history.v1';

  final KeyValueStore _store;
  final List<String> _items;

  PlayHistory._(this._store, this._items);

  factory PlayHistory.load(KeyValueStore store) {
    final raw = store.get(_key);
    var items = <String>[];
    if (raw != null) {
      try {
        final parsed = jsonDecode(raw);
        if (parsed is List) {
          items = parsed
              .whereType<String>()
              .where((t) => t.isNotEmpty)
              .toList();
        }
      } on FormatException {
        items = [];
      }
    }
    if (items.length > historyCap) items = items.sublist(items.length - historyCap);
    return PlayHistory._(store, items);
  }

  /// Tracks the history, most recent last. Consecutive duplicates are
  /// ignored (a reload of the same head is not a new history item).
  void push(String trackId) {
    if (_items.isNotEmpty && _items.last == trackId) return;
    _items.add(trackId);
    if (_items.length > historyCap) {
      _items.removeRange(0, _items.length - historyCap);
    }
    _persist();
  }

  /// The history item before the current one, or null when there is none
  /// (or the previous item equals the current track).
  String? previous(String? currentTrackId) {
    if (_items.length < 2) return null;
    final prev = _items[_items.length - 2];
    if (prev.isEmpty) return null;
    if (currentTrackId != null && prev == currentTrackId) return null;
    return prev;
  }

  List<String> get items => List.unmodifiable(_items);

  void _persist() {
    _store.set(_key, jsonEncode(_items));
  }
}