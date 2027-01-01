// Enrollment UI (android-app spec scenario "Enrollment with a token"):
// paste the administrator-issued single-use token, run the platform
// passkey creation ceremony, land signed in. Failure states stay
// explicit: cancellation, provider unavailability (spec scenario
// "Passkey provider unavailable"), and server errors each say what
// happened.

import 'package:material_ui/material_ui.dart';

import '../auth/auth_service.dart';
import '../auth/enrollment_qr.dart';
import '../auth/passkey_provider.dart';
import '../net/locast_client.dart';
import 'scan_screen.dart';

class AuthScreen extends StatefulWidget {
  final AuthService auth;
  final ValueChanged<SessionUser> onSignedIn;

  const AuthScreen({super.key, required this.auth, required this.onSignedIn});

  @override
  State<AuthScreen> createState() => _AuthScreenState();
}

class _AuthScreenState extends State<AuthScreen> {
  final TextEditingController _token = TextEditingController();
  String? _status;
  bool _busy = false;

  @override
  void dispose() {
    _token.dispose();
    super.dispose();
  }

  Future<void> _enroll() async {
    final token = _token.text.trim();
    if (token.isEmpty) {
      setState(() => _status = 'Paste the enrollment token from your admin.');
      return;
    }
    setState(() {
      _busy = true;
      _status = 'Requesting registration options…';
    });
    try {
      final user = await widget.auth.enroll(token);
      if (!mounted) return;
      widget.onSignedIn(user);
    } on PasskeyCeremonyException catch (err) {
      debugPrint('enroll: ceremony failure: $err');
      if (!mounted) return;
      setState(() => _status = switch (err.failure) {
            PasskeyCeremonyFailure.cancelled => 'Passkey creation was cancelled.',
            PasskeyCeremonyFailure.unavailable =>
              'Authentication unavailable: this device has no working '
                  'passkey provider.',
            PasskeyCeremonyFailure.failed =>
              'Passkey creation failed${err.detail == null ? '' : ': ${err.detail}'}',
          });
    } on LocastException catch (err) {
      debugPrint('enroll: server failure: ${err.message}');
      if (!mounted) return;
      setState(() => _status = 'Enrollment failed: ${err.message}');
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  Future<void> _scan() async {
    final raw = await Navigator.of(context).push<String>(
      MaterialPageRoute(builder: (_) => const ScanScreen()),
    );
    if (raw == null || !mounted) return;
    final scan = parseEnrollmentQr(raw, widget.auth.rpId);
    final qr = scan.qr;
    if (qr == null) {
      setState(() => _status = switch (scan.rejection) {
            EnrollmentQrRejection.notEnrollmentUrl =>
              'That QR is not a locast enrollment link.',
            EnrollmentQrRejection.hostMismatch =>
              'This QR was minted for ${scan.scannedHost}, not the '
                  'configured server — the token was not used.',
            EnrollmentQrRejection.missingToken =>
              'The enrollment link carries no token.',
            null => 'Unexpected scan result.',
          });
      return;
    }
    _token.text = qr.token;
    setState(() => _status = 'Token captured from QR — tap Create passkey.');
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
            Text('Sign in with a passkey',
                style: Theme.of(context).textTheme.headlineSmall),
            const SizedBox(height: 8),
            const Text(
              'Enrollment uses a single-use token from your administrator. '
              'Your passkey stays on this device.',
            ),
            const SizedBox(height: 16),
            TextField(
              controller: _token,
              decoration: const InputDecoration(labelText: 'Enrollment token'),
              onSubmitted: (_) => _busy ? null : _enroll(),
            ),
            const SizedBox(height: 16),
            FilledButton(
              onPressed: _busy ? null : _enroll,
              child: Text(_busy ? 'Creating passkey…' : 'Create passkey'),
            ),
            const SizedBox(height: 8),
            OutlinedButton(
              onPressed: _busy ? null : _scan,
              child: const Text('Scan QR instead'),
            ),
            if (_status != null) ...[
              const SizedBox(height: 16),
              Text(_status!),
            ],
          ],
        ),
      ),
    );
  }
}