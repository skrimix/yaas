import 'dart:async';
import 'dart:io';
import 'dart:ui';

import 'package:desktop_window/desktop_window.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:dynamic_color/dynamic_color.dart';
import 'package:file_picker/file_picker.dart';
import 'package:system_date_time_format/system_date_time_format.dart';
import 'utils/theme_utils.dart' as app_theme;
import 'package:provider/provider.dart';
import 'package:flutter_localizations/flutter_localizations.dart';
import 'package:video_player_media_kit/video_player_media_kit.dart';
import 'src/l10n/app_localizations.dart';
import 'package:rinf/rinf.dart';
import 'package:toastification/toastification.dart'; // TODO: find an alternative
import 'src/bindings/bindings.dart' as messages;
import 'widgets/screens/error_screen.dart';
import 'widgets/common/drag_drop_overlay.dart';
import 'providers/device_state.dart';
import 'providers/adb_state.dart';
import 'providers/casting_state.dart';
import 'providers/cloud_apps_state.dart';
import 'providers/task_state.dart';
import 'providers/settings_state.dart';
import 'providers/log_state.dart';
import 'providers/app_state.dart';
import 'providers/app_update_state.dart';
import 'navigation.dart';
import 'widgets/common/status_bar.dart';
import 'widgets/common/app_update_banner.dart';
import 'utils/utils.dart';
import 'widgets/dialogs/active_tasks_close_dialog.dart';

const _startupChannel = MethodChannel('yaas/startup');

void _logStartupStderr(String message) {
  try {
    stderr.writeln(message);
  } catch (_) {}
}

void _installStartupHooks() {
  var firstFrameDone = false;

  final prevFlutterOnError = FlutterError.onError;
  FlutterError.onError = (details) {
    if (!firstFrameDone && !details.silent) {
      _logStartupStderr(
        '[YAAS] Startup FlutterError: ${details.exceptionAsString()}\n${details.stack ?? ''}',
      );
    }
    if (prevFlutterOnError != null) {
      prevFlutterOnError(details);
    } else {
      FlutterError.presentError(details);
    }
  };

  final prevPlatformOnError = PlatformDispatcher.instance.onError;
  PlatformDispatcher.instance.onError = (error, stack) {
    if (!firstFrameDone) {
      _logStartupStderr('[YAAS] Startup unhandled error: $error\n$stack');
    }
    return prevPlatformOnError?.call(error, stack) ?? false;
  };

  WidgetsBinding.instance.waitUntilFirstFrameRasterized.then((_) async {
    firstFrameDone = true;
    if (!Platform.isMacOS) return;
    try {
      await _startupChannel.invokeMethod<void>('firstFrameRendered');
    } catch (_) {}
  });
}

void main() async {
  WidgetsFlutterBinding.ensureInitialized();
  _installStartupHooks();

  try {
    await FilePicker.skipEntitlementsChecks();
    await DesktopWindow.setMinWindowSize(const Size(800, 650));

    VideoPlayerMediaKit.ensureInitialized(
      macOS: true,
      windows: true,
      linux: true,
    );
  } catch (error, stackTrace) {
    _logStartupStderr(
      '[YAAS] Pre-runApp plugin initialization failed: $error\n$stackTrace',
    );
  }

  runApp(
    MultiProvider(
      providers: [
        ChangeNotifierProvider(create: (_) => DeviceState()),
        ChangeNotifierProvider(create: (_) => AdbStateProvider()),
        ChangeNotifierProvider(create: (_) => CastingState()),
        ChangeNotifierProvider(create: (_) => AppState()),
        ChangeNotifierProvider(
          lazy: false,
          create: (_) => CloudAppsState(),
        ),
        ChangeNotifierProvider(create: (_) => TaskState()),
        ChangeNotifierProvider(
          lazy: false,
          create: (_) => SettingsState()..load(),
        ),
        ChangeNotifierProvider(
          lazy: false,
          create: (context) =>
              AppUpdateState(settings: context.read<SettingsState>()),
        ),
        ChangeNotifierProvider(create: (_) => LogState()),
      ],
      child: const SDTFScope(child: YAASApp()),
    ),
  );

  await initializeRust(messages.assignRustSignal);

  messages.Toast.rustSignalStream.listen((message) {
    final toast = message.message;
    toastification.show(
      type: toast.error ? ToastificationType.error : ToastificationType.success,
      title: ToastText(toast.title),
      description: ToastText(toast.description),
      autoCloseDuration: Duration(milliseconds: toast.duration ?? 3000),
      style: ToastificationStyle.flat,
      backgroundColor: null,
      borderSide: BorderSide.none,
      alignment: Alignment.bottomRight,
    );
  });

  messages.RustPanic.rustSignalStream.listen((panic) {
    final appState = YAASApp.navigatorKey.currentContext?.read<AppState>();
    if (appState != null) {
      appState.setPanicMessage(panic.message.message);
    }
  });

  // Receive core build/version info
  messages.AppVersionInfo.rustSignalStream.listen((pack) {
    final info = pack.message;
    final appState = YAASApp.navigatorKey.currentContext?.read<AppState>();
    appState?.setCoreVersionInfo(info);
  });
}

class YAASApp extends StatefulWidget {
  static final navigatorKey = GlobalKey<NavigatorState>();

  const YAASApp({super.key});

  @override
  State<YAASApp> createState() => _YAASAppState();
}

class _YAASAppState extends State<YAASApp> {
  static const _shutdownWatchdog = Duration(seconds: 12);

  late final AppLifecycleListener _listener;
  Color? _linuxKdeAccent;
  bool _triedReadLinuxAccent = false;
  bool _exitRequestInProgress = false;

  @override
  void initState() {
    super.initState();
    _listener = AppLifecycleListener(
      onExitRequested: _handleExitRequested,
    );

    // Best-effort read of KDE accent color on Linux
    _maybeLoadLinuxAccent();
  }

  @override
  void dispose() {
    _listener.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return ToastificationWrapper(
      config: ToastificationConfig(
        // Increase the bottom margin for the toast notifications
        marginBuilder: (context, alignment) {
          final y = alignment.resolve(Directionality.of(context)).y;

          return switch (y) {
            <= -0.5 => const EdgeInsets.only(top: 12),
            >= 0.5 => const EdgeInsets.only(bottom: 16),
            _ => EdgeInsets.zero,
          };
        },
      ),
      child: DynamicColorBuilder(
        builder: (ColorScheme? lightDynamic, ColorScheme? darkDynamic) {
          final settings = context.watch<SettingsState>().settings;
          final seed = app_theme.seedFromKey(settings.seedColorKey);

          // If system color is enabled, prefer dynamic ColorScheme; otherwise use seed
          final ColorScheme lightScheme;
          final ColorScheme darkScheme;
          if (settings.useSystemColor) {
            final fallbackSeed = _linuxKdeAccent ?? seed;
            lightScheme = lightDynamic ??
                ColorScheme.fromSeed(
                    seedColor: fallbackSeed, brightness: Brightness.light);
            darkScheme = darkDynamic ??
                ColorScheme.fromSeed(
                    seedColor: fallbackSeed, brightness: Brightness.dark);
          } else {
            lightScheme = ColorScheme.fromSeed(
                seedColor: seed, brightness: Brightness.light);
            darkScheme = ColorScheme.fromSeed(
                seedColor: seed, brightness: Brightness.dark);
          }

          ThemeMode themeMode;
          switch (settings.themePreference) {
            case messages.ThemePreference.auto:
              themeMode = ThemeMode.system;
              break;
            case messages.ThemePreference.light:
              themeMode = ThemeMode.light;
              break;
            case messages.ThemePreference.dark:
              themeMode = ThemeMode.dark;
              break;
          }

          return MaterialApp(
            navigatorKey: YAASApp.navigatorKey,
            onGenerateTitle: (context) => AppLocalizations.of(context).appTitle,
            locale: context.watch<SettingsState>().locale,
            localizationsDelegates: const [
              AppLocalizations.delegate,
              GlobalMaterialLocalizations.delegate,
              GlobalWidgetsLocalizations.delegate,
              GlobalCupertinoLocalizations.delegate,
            ],
            supportedLocales: AppLocalizations.supportedLocales,
            themeMode: themeMode,
            theme: app_theme.buildAppTheme(lightScheme),
            darkTheme: app_theme.buildAppTheme(darkScheme),
            home: Consumer<AppState>(
              builder: (context, appState, child) {
                if (appState.panicMessage != null) {
                  return ErrorScreen(message: appState.panicMessage!);
                }
                return DragDropOverlay(
                  child: const SinglePage(),
                );
              },
            ),
          );
        },
      ),
    );
  }

  Future<void> _maybeLoadLinuxAccent() async {
    if (_triedReadLinuxAccent) return;
    _triedReadLinuxAccent = true;
    final color = await app_theme.readKdeAccent();
    if (!mounted) return;
    if (color != null) {
      setState(() => _linuxKdeAccent = color);
    }
  }

  Future<AppExitResponse> _handleExitRequested() async {
    if (_exitRequestInProgress) {
      return AppExitResponse.cancel;
    }
    _exitRequestInProgress = true;

    var shouldExit = false;
    try {
      final activeTaskCount = context.read<TaskState>().activeTasks.length;
      if (activeTaskCount > 0) {
        final dialogContext = YAASApp.navigatorKey.currentContext;
        if (dialogContext == null) {
          debugPrint(
              '[Shutdown] Navigator is not ready to confirm application exit');
          return AppExitResponse.cancel;
        }
        shouldExit = await showActiveTasksCloseDialog(
          context: dialogContext,
          activeTaskCount: activeTaskCount,
          prepareShutdown: _prepareRustShutdown,
        );
      } else {
        await _prepareRustShutdown();
        shouldExit = true;
      }

      if (!shouldExit) {
        return AppExitResponse.cancel;
      }

      finalizeRust();
      return AppExitResponse.exit;
    } finally {
      if (!shouldExit) {
        _exitRequestInProgress = false;
      }
    }
  }

  Future<void> _prepareRustShutdown() async {
    final ready = messages.AppShutdownReady.rustSignalStream.first.timeout(
      _shutdownWatchdog,
    );
    messages.AppShutdownRequest(
      installUpdate: context.read<AppUpdateState>().installOnExit,
    ).sendSignalToRust();

    try {
      final result = (await ready).message;
      if (result.timedOut) {
        debugPrint(
          '[Shutdown] Timed out with ${result.remainingTasks} tasks remaining',
        );
      }
    } on TimeoutException {
      debugPrint('[Shutdown] Rust shutdown handshake timed out');
    } catch (error, stackTrace) {
      debugPrint('[Shutdown] Rust shutdown handshake failed: $error');
      debugPrintStack(stackTrace: stackTrace);
    }
  }
}

class SinglePage extends StatefulWidget {
  const SinglePage({super.key});

  @override
  State<SinglePage> createState() => _SinglePageState();
}

class _SinglePageState extends State<SinglePage> {
  String? _currentPageKey;
  var _startupApplied = false;

  @override
  Widget build(BuildContext context) {
    final l10n = AppLocalizations.of(context);
    final appState = context.watch<AppState>();
    final settingsState = context.watch<SettingsState>();
    final allPages = AppPageRegistry.pages;
    final showDownloaderPages = settingsState.isDownloaderAvailable ||
        settingsState.isDownloaderInitializing ||
        settingsState.downloaderError != null;
    final showDonationPages = settingsState.isDownloaderAvailable &&
        settingsState.isDownloaderDonationConfigured;
    List<AppPageDefinition> pageDefinitions = allPages;
    if (!showDownloaderPages) {
      pageDefinitions =
          pageDefinitions.where((p) => p.key != 'downloads').toList();
    }
    if (!showDonationPages) {
      pageDefinitions =
          pageDefinitions.where((p) => p.key != 'donate').toList();
    }
    final destinations = pageDefinitions
        .map((page) => page.toNavigationDestination(l10n))
        .toList();

    // Apply startup page once when settings are loaded.
    if (!_startupApplied && settingsState.hasLoaded) {
      final startupKey = settingsState.settings.startupPageKey;
      final hasStartupPage =
          pageDefinitions.any((page) => page.key == startupKey);
      if (hasStartupPage) {
        _currentPageKey = startupKey;
      }
      _startupApplied = true;
    }

    // Handle external navigation requests
    final requestedPageKey = appState.takeNavigationRequest();
    if (requestedPageKey != null) {
      final hasRequestedPage =
          pageDefinitions.any((page) => page.key == requestedPageKey);
      if (hasRequestedPage) {
        _currentPageKey = requestedPageKey;
      } else {
        debugPrint("ERROR: Requested page key \"$requestedPageKey\" not found");
      }
    }

    // Ensure we always have a valid current page key.
    if (_currentPageKey == null ||
        !pageDefinitions.any((page) => page.key == _currentPageKey)) {
      if (pageDefinitions.isNotEmpty) {
        final homePage = pageDefinitions.firstWhere(
          (page) => page.key == 'home',
          orElse: () => pageDefinitions.first,
        );
        _currentPageKey = homePage.key;
      }
    }

    final pageIndex = _pageIndexForKey(_currentPageKey!, pageDefinitions) ?? 0;

    final labelType =
        switch (settingsState.settings.navigationRailLabelVisibility) {
      messages.NavigationRailLabelVisibility.all => NavigationRailLabelType.all,
      messages.NavigationRailLabelVisibility.selected =>
        NavigationRailLabelType.selected,
    };
    return Scaffold(
        body: Row(
      children: [
        SafeArea(
            child: NavigationRail(
          backgroundColor: Theme.of(context).colorScheme.surfaceContainerLow,
          labelType: labelType,
          destinations: destinations,
          selectedIndex: pageIndex,
          onDestinationSelected: (index) => setState(
            () => _currentPageKey = pageDefinitions[index].key,
          ),
        )),
        Expanded(
          child: Column(
            children: [
              if (appState.coreVersionInfo?.releaseChannel == 'development' &&
                  _currentPageKey != 'about')
                const AppUpdateBanner(),
              Expanded(
                child: AnimatedSwitcher(
                  duration: const Duration(milliseconds: 100),
                  child: SizedBox.expand(
                    key: ValueKey(_currentPageKey),
                    child: pageDefinitions[pageIndex].buildContent(),
                  ),
                ),
              ),
              const StatusBar(),
            ],
          ),
        ),
      ],
    ));
  }

  int? _pageIndexForKey(
    String pageKey,
    List<AppPageDefinition> definitions,
  ) {
    for (var i = 0; i < definitions.length; i++) {
      if (definitions[i].key == pageKey) {
        return i;
      }
    }
    return null;
  }
}
