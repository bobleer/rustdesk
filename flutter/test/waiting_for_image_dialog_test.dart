import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';

class _Binding extends Fake implements RustdeskImpl {
  int refreshes = 0;
  final reconnects = <bool>[];

  @override
  Future<void> sessionRefresh(
      {required SessionID sessionId,
      required int display,
      dynamic hint}) async {
    refreshes++;
  }

  @override
  Future<void> sessionReconnect(
      {required SessionID sessionId,
      required bool forceRelay,
      dynamic hint}) async {
    reconnects.add(forceRelay);
  }

  @override
  Future<void> sessionSendMouse(
      {required SessionID sessionId,
      required String msg,
      dynamic hint}) async {}

  @override
  Future<String?> sessionGetViewStyle(
          {required SessionID sessionId, dynamic hint}) async =>
      null;

  @override
  Future<String?> sessionGetScrollStyle(
          {required SessionID sessionId, dynamic hint}) async =>
      null;

  @override
  Future<int?> sessionGetEdgeScrollEdgeThickness(
          {required SessionID sessionId, dynamic hint}) async =>
      null;

  @override
  String translate(
          {required String name, required String locale, dynamic hint}) =>
      name;

  @override
  String mainGetLocalOption({required String key, dynamic hint}) => '';

  @override
  String getLocalFlutterOption({required String k, dynamic hint}) => '';

  @override
  bool isDisableAb({dynamic hint}) => false;

  @override
  bool isDisableAccount({dynamic hint}) => false;

  @override
  bool isDisableGroupPanel({dynamic hint}) => false;

  @override
  Future<void> sessionOnWaitingForImageDialogShow(
      {required SessionID sessionId, dynamic hint}) async {}

  @override
  Future<void> sessionInputOsPassword(
      {required SessionID sessionId,
      required String value,
      dynamic hint}) async {}
}

void main() {
  final binding = _Binding();
  setUpAll(() async {
    isTest = true;
    platformFFI.setBindingForTesting(binding);
    await initGlobalFFI();
  });

  setUp(() {
    binding.refreshes = 0;
    binding.reconnects.clear();
    gFFI.ffiModel.clear();
    gFFI.ffiModel.waitForFirstImage.value = true;
  });

  // A reconnect to an already selected Windows session reports the wait twice.
  testWidgets('no waiting dialog is left after a repeated wait is dismissed',
      (tester) async {
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      home: const Scaffold(),
    ));
    final model = gFFI.ffiModel;
    for (var i = 0; i < 2; i++) {
      model.showConnectedWaitingForImage(gFFI.dialogManager, gFFI.sessionId,
          'success', 'Successful', kMsgboxTextWaitingForImage);
    }
    await tester.pump();
    expect(find.text(kMsgboxTextWaitingForImage), findsWidgets);

    // Both the first frame and leaving the remote page end in dismissAll().
    gFFI.dialogManager.dismissAll();
    await tester.pump(const Duration(seconds: 2));
    expect(find.text(kMsgboxTextWaitingForImage), findsNothing);
  });

  testWidgets(
      'OpenBitFun refreshes, reconnects twice, then offers manual retry',
      (tester) async {
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      home: const Scaffold(),
    ));
    for (var attempt = 0; attempt < 3; attempt++) {
      gFFI.dialogManager.dismissAll();
      gFFI.ffiModel.showOpenBitFunWaitingForImage();
      await tester.pump();
      expect(find.text(kMsgboxTextWaitingForImage), findsOneWidget);
      await tester.pump(const Duration(seconds: 2));
      expect(binding.refreshes, attempt + 1);
      expect(binding.reconnects.length, attempt);
      await tester.pump(const Duration(seconds: 8));
      await tester.pump();
    }
    await tester.pump(const Duration(minutes: 1));
    expect(binding.reconnects, [false, false]);
    expect(find.text('Timeout'), findsOneWidget);
    await tester.tap(find.text('Reconnect'));
    await tester.pump();
    expect(binding.reconnects, [false, false, false]);
    expect(find.text('Timeout'), findsNothing);
    gFFI.dialogManager.dismissAll();
    await tester.pumpAndSettle();
  });

  testWidgets('a frame or a dismissed OpenBitFun wait stops recovery',
      (tester) async {
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      home: const Scaffold(),
    ));
    final model = gFFI.ffiModel;
    model.showOpenBitFunWaitingForImage();
    gFFI.dialogManager.dismissAll();
    await tester.pump();
    await tester.pump(const Duration(seconds: 12));
    expect(binding.refreshes, 0);
    model.showOpenBitFunWaitingForImage();
    await tester.pump(const Duration(seconds: 1));
    model.showOpenBitFunWaitingForImage();
    await tester.pump();
    await tester.pump(const Duration(seconds: 1));
    expect(binding.refreshes, 1);
    await gFFI.onEvent2UIRgba();
    await tester.pump(const Duration(seconds: 12));
    expect(binding.reconnects, isEmpty);
    expect(find.text(kMsgboxTextWaitingForImage), findsNothing);
  });

  testWidgets('automatic reconnect never dismisses a newer prompt',
      (tester) async {
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      home: const Scaffold(),
    ));
    gFFI.ffiModel.showOpenBitFunWaitingForImage();
    gFFI.dialogManager.show((setState, close, context) =>
        const CustomAlertDialog(content: Text('Approval')));
    await tester.pump();
    await tester.pump(const Duration(seconds: 12));
    expect(binding.reconnects, isEmpty);
    expect(find.text('Approval'), findsOneWidget);
    gFFI.dialogManager.dismissAll();
    await tester.pump();
  });
}
