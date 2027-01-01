// Dart side of the passkey provider interface (android-app design D3):
// the app talks to this contract, never to a concrete provider. The GMS
// Credential Manager backport arrives through the Kotlin channel as
// adapter #1; future adapters (platform Credential Manager on API 34+,
// FIDO2 security keys) slot in without app-code changes. A device without
// a working provider gets the spec'd "authentication unavailable" state
// (spec scenario "Passkey provider unavailable"), never an opaque crash.

import 'dart:convert';

import 'package:flutter/services.dart';

enum PasskeyCeremonyFailure { cancelled, unavailable, failed }

class PasskeyCeremonyException implements Exception {
  final PasskeyCeremonyFailure failure;
  final String? detail;

  PasskeyCeremonyException(this.failure, [this.detail]);

  factory PasskeyCeremonyException.fromPlatform(PlatformException err) {
    final failure = switch (err.code) {
      'cancelled' => PasskeyCeremonyFailure.cancelled,
      'unavailable' => PasskeyCeremonyFailure.unavailable,
      _ => PasskeyCeremonyFailure.failed,
    };
    return PasskeyCeremonyException(failure, err.message);
  }

  @override
  String toString() =>
      'passkey ceremony ${failure.name}${detail == null ? '' : ': $detail'}';
}

abstract interface class PasskeyProvider {
  /// Whether a working passkey provider is present on this device.
  Future<bool> isAvailable();

  /// Runs the creation ceremony with the shaped server options and returns
  /// the attestation credential payload (webauthn-rs wire format).
  Future<Map<String, dynamic>> create(Map<String, dynamic> options);

  /// Runs the assertion ceremony and returns the credential payload.
  Future<Map<String, dynamic>> get(Map<String, dynamic> options);
}

/// Adapter #1: the Kotlin Credential Manager channel (GMS backport below
/// API 34, platform Credential Manager from API 34).
class MethodChannelPasskeyProvider implements PasskeyProvider {
  static const channelName = 'so.savant.locast/passkeys';

  final MethodChannel _channel;

  MethodChannelPasskeyProvider({MethodChannel? channel})
      : _channel = channel ?? const MethodChannel(channelName);

  @override
  Future<bool> isAvailable() async =>
      await _channel.invokeMethod<bool>('isAvailable') ?? false;

  @override
  Future<Map<String, dynamic>> create(Map<String, dynamic> options) =>
      _ceremony('create', options);

  @override
  Future<Map<String, dynamic>> get(Map<String, dynamic> options) =>
      _ceremony('get', options);

  Future<Map<String, dynamic>> _ceremony(
    String method,
    Map<String, dynamic> options,
  ) async {
    try {
      final payload = await _channel.invokeMethod<Object?>(
        method,
        {'requestJson': jsonEncode(options)},
      );
      if (payload is Map) {
        return payload.cast<String, dynamic>();
      }
      throw PasskeyCeremonyException(
          PasskeyCeremonyFailure.failed, 'the provider returned no credential');
    } on PlatformException catch (err) {
      throw PasskeyCeremonyException.fromPlatform(err);
    }
  }
}

/// Shapes server options for Credential Manager. Browsers derive the
/// relying party from the page origin; a native app has no origin, so the
/// configured endpoint's host is stated explicitly (android-app spec
/// "Client is configured with a server endpoint").
Map<String, dynamic> shapeLoginOptions(
  Map<String, dynamic> options,
  String rpId,
) {
  final shaped = Map<String, dynamic>.from(options);
  shaped.putIfAbsent('rpId', () => rpId);
  return shaped;
}

Map<String, dynamic> shapeCreateOptions(
  Map<String, dynamic> options,
  String rpId,
) {
  final shaped = Map<String, dynamic>.from(options);
  final rp = shaped['rp'];
  if (rp is Map) {
    shaped['rp'] = {...rp, 'id': rp['id'] ?? rpId};
  } else {
    shaped['rp'] = {'id': rpId, 'name': 'locast'};
  }
  return shaped;
}