import 'dart:ffi' hide Size;
import 'dart:io' show Platform;

import 'package:ffi/ffi.dart';

import 'package:win32/win32.dart' as win32;

String? getWindowsLocalAppData_() {
  if (!Platform.isWindows) return null;
  return using((arena) {
    final id =
        win32.GUIDFromString(win32.FOLDERID_LocalAppData, allocator: arena);
    final folder = arena<Pointer<Utf16>>();
    try {
      final hr = win32.SHGetKnownFolderPath(id, 0, 0, folder);
      if (win32.FAILED(hr) || folder.value == nullptr) return null;
      return folder.value.toDartString();
    } finally {
      // The shell owns the allocator for the returned string, even on failure.
      if (folder.value != nullptr) win32.CoTaskMemFree(folder.value);
    }
  });
}

/// Get windows target build number.
///
/// [Note]
/// Please use this function wrapped with `Platform.isWindows`.
int getWindowsTargetBuildNumber_() {
  final rtlGetVersion = DynamicLibrary.open('ntdll.dll').lookupFunction<
      Void Function(Pointer<win32.OSVERSIONINFOEX>),
      void Function(Pointer<win32.OSVERSIONINFOEX>)>('RtlGetVersion');
  final osVersionInfo = _getOSVERSIONINFOEXPointer();
  rtlGetVersion(osVersionInfo);
  int buildNumber = osVersionInfo.ref.dwBuildNumber;
  calloc.free(osVersionInfo);
  return buildNumber;
}

/// Get the lines a wheel notch scrolls, as Flutter's Windows embedder reads them.
///
/// [Note]
/// Please use this function wrapped with `Platform.isWindows`.
int getWheelScrollLines_() {
  const spiGetWheelScrollLines = 0x0068;
  final lines = calloc<Uint32>()..value = 3;
  win32.SystemParametersInfo(spiGetWheelScrollLines, 0, lines, 0);
  final value = lines.value;
  calloc.free(lines);
  return value;
}

/// Get Windows OS version pointer
///
/// [Note]
/// Please use this function wrapped with `Platform.isWindows`.
Pointer<win32.OSVERSIONINFOEX> _getOSVERSIONINFOEXPointer() {
  final pointer = calloc<win32.OSVERSIONINFOEX>();
  pointer.ref
    ..dwOSVersionInfoSize = sizeOf<win32.OSVERSIONINFOEX>()
    ..dwBuildNumber = 0
    ..dwMajorVersion = 0
    ..dwMinorVersion = 0
    ..dwPlatformId = 0
    ..szCSDVersion = ''
    ..wServicePackMajor = 0
    ..wServicePackMinor = 0
    ..wSuiteMask = 0
    ..wProductType = 0
    ..wReserved = 0;
  return pointer;
}
