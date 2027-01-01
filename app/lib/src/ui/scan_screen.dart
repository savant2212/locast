// Camera scan of the enrollment QR (enrollment-qr spec): first detection
// wins and the raw scanned text pops to the caller, which owns parsing
// and the rejection states. The camera only opens AFTER the runtime
// permission grant — opening it during the dialog fails and would force
// the user to re-enter the screen (drill finding, 2027-01-01). Camera
// denied/absent keeps the screen as an explanation, never a crash (spec
// scenario "Camera unavailable keeps manual entry").

import 'package:material_ui/material_ui.dart';
import 'package:mobile_scanner/mobile_scanner.dart';
import 'package:permission_handler/permission_handler.dart';

enum _CameraGate { requesting, ready, denied }

class ScanScreen extends StatefulWidget {
  const ScanScreen({super.key});

  @override
  State<ScanScreen> createState() => _ScanScreenState();
}

class _ScanScreenState extends State<ScanScreen> {
  final MobileScannerController _controller = MobileScannerController();
  bool _handled = false;
  _CameraGate _gate = _CameraGate.requesting;

  @override
  void initState() {
    super.initState();
    _ensurePermission();
  }

  Future<void> _ensurePermission() async {
    final status = await Permission.camera.request();
    if (!mounted) return;
    setState(() => _gate = status.isGranted ? _CameraGate.ready : _CameraGate.denied);
  }

  void _onDetect(BarcodeCapture capture) {
    if (_handled) return;
    for (final barcode in capture.barcodes) {
      final raw = barcode.rawValue;
      if (raw == null || raw.isEmpty) continue;
      _handled = true;
      Navigator.of(context).pop(raw);
      return;
    }
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      appBar: AppBar(title: const Text('Scan enrollment QR')),
      body: switch (_gate) {
        _CameraGate.requesting => const Center(
            child: Padding(
              padding: EdgeInsets.all(24),
              child: Column(
                mainAxisSize: MainAxisSize.min,
                children: [
                  CircularProgressIndicator(),
                  SizedBox(height: 16),
                  Text('Requesting camera access…'),
                ],
              ),
            ),
          ),
        _CameraGate.denied => Center(
            child: Padding(
              padding: EdgeInsets.all(24),
              child: Text(
                'Camera access is needed to scan the enrollment QR. '
                'Manual entry remains available.',
              ),
            ),
          ),
        _CameraGate.ready =>
          MobileScanner(controller: _controller, onDetect: _onDetect),
      },
    );
  }
}