#include "flutter_window.h"
#include "file_drop_channel.h"

#include <desktop_multi_window/desktop_multi_window_plugin.h>
#include <texture_rgba_renderer/texture_rgba_renderer_plugin_c_api.h>
#include <flutter_gpu_texture_renderer/flutter_gpu_texture_renderer_plugin_c_api.h>

#include "flutter/generated_plugin_registrant.h"

#include <flutter/event_channel.h>
#include <flutter/event_sink.h>
#include <flutter/event_stream_handler_functions.h>
#include <flutter/method_channel.h>
#include <flutter/standard_method_codec.h>
#include <flutter_windows.h>

#include <windows.h>

#include <cstring>
#include <optional>
#include <memory>

#include "utils.h"
#include "win32_desktop.h"

namespace {

// If the window is resized between the creation of the Flutter surface and the
// present of the first frame - which is what the PowerToys FancyZones option
// "Move newly created windows to their last known zone" does - the embedder's
// resize synchronization enters kResizeStarted and from then on only presents
// frames that match the new size. A frame already generated for the old size
// is rejected, nothing schedules a matching one, and the window stays white
// until a real resize re-enters OnWindowSizeChanged, which resets the resize
// target and resends the window metrics. That is why minimize/restore heals
// it; ForceChildRefresh() below does the same programmatically.
// https://github.com/rustdesk/rustdesk/issues/6756
// https://github.com/flutter/flutter/issues/159630
//
// The timer below drives that recovery. Two subtleties, verified against the
// embedder sources (identical in 3.24.5 and 3.44.0):
// - FlutterViewController::ForceRedraw() only schedules a frame when NO resize
//   is pending (resize_status_ == kDone), so it cannot heal the wedge above.
//   It is kept as a cheap first kick for the case it was designed for: a
//   window created hidden and shown later, with nothing scheduling a frame.
// - The SetNextFrameCallback used to detect the first frame fires when a frame
//   is GENERATED (raster thread), even if the resize gate then rejects its
//   present. So it must not be the only stop condition: one final
//   ForceChildRefresh() is issued to guarantee a present at the current size.
//   Note this premise is not load-bearing, and the redundancy is deliberate:
//   if the callback in fact only fired on a successful present, then
//   first_frame_rendered_ would stay false and the timer below would keep
//   nudging until it healed.
// This also relies on HandleTopLevelWindowProc not consuming WM_TIMER (no
// plugin registers a delegate for it today).
constexpr UINT_PTR kForceRedrawTimerId = 0xFB15;
constexpr UINT kForceRedrawIntervalMs = 200;
// Give up eventually (with a log), so a genuinely stuck engine doesn't keep a
// timer alive forever. 25 * 200ms covers slow starts comfortably.
constexpr UINT kForceRedrawMaxTries = 25;
// The first ticks use the cheap ForceRedraw(); later ticks use
// ForceChildRefresh(), which may block the platform thread for up to 2x100ms
// per call (each nudge re-enters the 100ms resize wait).
constexpr UINT kForceRedrawCheapTries = 2;

// A nonzero intermediate width can time out before Flutter resizes its surface.
// Restoring the old width then leaves that intermediate resize pending. Zero
// width resends metrics without creating a new resize target, as in the plugin.
void ForceChildRefresh(HWND child) {
  if (!child) {
    return;
  }
  // FancyZones can queue a hide before the Flutter view is reparented.
  if ((GetWindowLongPtr(child, GWL_STYLE) & WS_VISIBLE) == 0) {
    ShowWindow(child, SW_SHOWNA);
  }
  RECT rect;
  GetWindowRect(child, &rect);
  LONG width = rect.right - rect.left;
  LONG height = rect.bottom - rect.top;
  SetWindowPos(child, nullptr, 0, 0, 0, height,
               SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOMOVE | SWP_FRAMECHANGED);
  SetWindowPos(child, nullptr, 0, 0, width, height,
               SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOMOVE | SWP_FRAMECHANGED);
}

}  // namespace

struct FlutterWindow::CmDropBar {
  std::string token;
  WINDOWPLACEMENT placement{};
  LONG_PTR ex_style = 0;
  bool visible = false;
  COLORREF color_key = 0;
  BYTE alpha = 255;
  DWORD layer_flags = 0;

  bool Save(HWND hwnd) {
    placement.length = sizeof(placement);
    if (!GetWindowPlacement(hwnd, &placement)) return false;
    // SW_SHOWMAXIMIZED would activate the CM on restore.
    if (placement.showCmd == SW_SHOWMAXIMIZED) return false;
    visible = IsWindowVisible(hwnd) != FALSE;
    ex_style = GetWindowLongPtr(hwnd, GWL_EXSTYLE);
    // hideCmWindow also makes the CM fully transparent via window_manager.
    return !(ex_style & WS_EX_LAYERED) ||
           GetLayeredWindowAttributes(hwnd, &color_key, &alpha, &layer_flags);
  }

  bool Show(HWND hwnd) {
    POINT cursor;
    if (!GetCursorPos(&cursor)) return false;
    HMONITOR monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
    MONITORINFO info{};
    info.cbSize = sizeof(info);
    if (!GetMonitorInfo(monitor, &info)) return false;
    const int dpi = static_cast<int>(FlutterDesktopGetDpiForMonitor(monitor));
    const int width = MulDiv(360, dpi, 96);
    const int height = MulDiv(64, dpi, 96);
    const RECT& work = info.rcWork;
    const int x = work.left + (work.right - work.left - width) / 2;
    const int y = work.top + MulDiv(16, dpi, 96);

    SetLastError(ERROR_SUCCESS);
    if (!SetWindowLongPtr(hwnd, GWL_EXSTYLE, ex_style | WS_EX_NOACTIVATE) &&
        GetLastError() != ERROR_SUCCESS) return false;
    if (IsIconic(hwnd)) ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    if (!SetWindowPos(hwnd, HWND_TOPMOST, x, y, width, height,
                      SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_FRAMECHANGED)) {
      return false;
    }
    if (layer_flags && !SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA)) {
      return false;
    }
    if (!IsWindowVisible(hwnd)) ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    return IsWindowVisible(hwnd) && !IsIconic(hwnd) && !IsZoomed(hwnd);
  }

  bool Restore(HWND hwnd) {
    token.clear();
    bool ok = !layer_flags || SetLayeredWindowAttributes(
        hwnd, color_key, alpha, layer_flags);
    if (placement.showCmd == SW_SHOWMINIMIZED) {
      placement.showCmd = SW_SHOWMINNOACTIVE;
    } else if (placement.showCmd == SW_SHOWNORMAL) {
      placement.showCmd = visible ? SW_SHOWNOACTIVATE : SW_HIDE;
    }
    if (!SetWindowPlacement(hwnd, &placement)) ok = false;
    if (!visible) ShowWindow(hwnd, SW_HIDE);
    const HWND z = (ex_style & WS_EX_TOPMOST) ? HWND_TOPMOST : HWND_NOTOPMOST;
    if (!SetWindowPos(hwnd, z, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE |
                      SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_FRAMECHANGED)) {
      ok = false;
    }
    SetLastError(ERROR_SUCCESS);
    if (!SetWindowLongPtr(hwnd, GWL_EXSTYLE, ex_style) &&
        GetLastError() != ERROR_SUCCESS) ok = false;
    return ok;
  }
};

FlutterWindow::FlutterWindow(const flutter::DartProject& project)
    : project_(project) {}

FlutterWindow::~FlutterWindow() {}

bool FlutterWindow::OnCreate() {
  if (!Win32Window::OnCreate()) {
    return false;
  }

  RECT frame = GetClientArea();

  // The size here must match the window dimensions to avoid unnecessary surface
  // creation / destruction in the startup path.
  flutter_controller_ = std::make_unique<flutter::FlutterViewController>(
      frame.right - frame.left, frame.bottom - frame.top, project_);
  // Ensure that basic setup of the controller was successful.
  if (!flutter_controller_->engine() || !flutter_controller_->view()) {
    return false;
  }
  RegisterPlugins(flutter_controller_->engine());

  const auto args = GetCommandLineArguments();
  if (!args.empty() && std::strcmp(args.front().c_str(), "--cm") == 0) {
    flutter::MethodChannel<> bar_channel(
        flutter_controller_->engine()->messenger(), "rustdesk/cm-drop-bar",
        &flutter::StandardMethodCodec::GetInstance());
    bar_channel.SetMethodCallHandler([this](const auto& call, auto result) {
      const auto* token = call.arguments()
          ? std::get_if<std::string>(call.arguments()) : nullptr;
      if (!token || token->find_first_not_of("0123456789") != std::string::npos ||
          token->find_first_not_of('0') == std::string::npos) {
        return result->Success(flutter::EncodableValue(false));
      }
      bool ok = false;
      if (call.method_name() == "show") {
        if (!cm_drop_bar_) {
          auto bar = std::make_unique<CmDropBar>();
          if (!bar->Save(GetHandle())) {
            return result->Success(flutter::EncodableValue(false));
          }
          cm_drop_bar_ = std::move(bar);
        }
        cm_drop_bar_->token = *token;
        ok = cm_drop_bar_->Show(GetHandle());
        if (!ok) {
          cm_drop_bar_->Restore(GetHandle());
          cm_drop_bar_.reset();
        }
      } else if (call.method_name() == "hide" && cm_drop_bar_ &&
                 cm_drop_bar_->token == *token) {
        ok = cm_drop_bar_->Restore(GetHandle());
        cm_drop_bar_.reset();
      }
      result->Success(flutter::EncodableValue(ok));
    });
  }

  flutter::MethodChannel<> channel(
    flutter_controller_->engine()->messenger(),
    "org.rustdesk.rustdesk/host",
    &flutter::StandardMethodCodec::GetInstance());

  channel.SetMethodCallHandler(
    [](const flutter::MethodCall<>& call, std::unique_ptr<flutter::MethodResult<>> result) {
      if (call.method_name() == "bumpMouse") {
        auto arguments = call.arguments();

        int dx = 0, dy = 0;

        if (std::holds_alternative<flutter::EncodableMap>(*arguments)) {
          auto argsMap = std::get<flutter::EncodableMap>(*arguments);

          auto dxIt = argsMap.find(flutter::EncodableValue("dx"));
          auto dyIt = argsMap.find(flutter::EncodableValue("dy"));

          if ((dxIt != argsMap.end()) && std::holds_alternative<int>(dxIt->second)) {
            dx = std::get<int>(dxIt->second);
          }
          if ((dyIt != argsMap.end()) && std::holds_alternative<int>(dyIt->second)) {
            dy = std::get<int>(dyIt->second);
          }
        } else if (std::holds_alternative<flutter::EncodableList>(*arguments)) {
          auto argsList = std::get<flutter::EncodableList>(*arguments);

          if ((argsList.size() >= 1) && std::holds_alternative<int>(argsList[0])) {
            dx = std::get<int>(argsList[0]);
          }
          if ((argsList.size() >= 2) && std::holds_alternative<int>(argsList[1])) {
            dy = std::get<int>(argsList[1]);
          }
        }

        bool succeeded = Win32Desktop::BumpMouse(dx, dy);

        result->Success(succeeded);
      }
    });

  DesktopMultiWindowSetWindowCreatedCallback([](void *controller) {
    auto *flutter_view_controller =
        reinterpret_cast<flutter::FlutterViewController *>(controller);
    auto *registry = flutter_view_controller->engine();
    RegisterRemoteFileDropChannel(registry->GetRegistrarForPlugin("RemoteFileDrop"));
    TextureRgbaRendererPluginCApiRegisterWithRegistrar(
        registry->GetRegistrarForPlugin("TextureRgbaRendererPlugin"));
    FlutterGpuTextureRendererPluginCApiRegisterWithRegistrar(
        registry->GetRegistrarForPlugin("FlutterGpuTextureRendererPluginCApi"));
  });
  SetChildContent(flutter_controller_->view()->GetNativeWindow());

  // See the comment on kForceRedrawTimerId above.
  flutter_controller_->engine()->SetNextFrameCallback(
      [this]() { first_frame_rendered_ = true; });
  SetTimer(GetHandle(), kForceRedrawTimerId, kForceRedrawIntervalMs, nullptr);

  return true;
}

void FlutterWindow::OnDestroy() {
  KillTimer(GetHandle(), kForceRedrawTimerId);
  if (flutter_controller_) {
    flutter_controller_ = nullptr;
  }

  Win32Window::OnDestroy();
}

LRESULT
FlutterWindow::MessageHandler(HWND hwnd, UINT const message,
                              WPARAM const wparam,
                              LPARAM const lparam) noexcept {
  if (cm_drop_bar_) {
    if (message == WM_MOUSEACTIVATE) return MA_NOACTIVATE;
    if (message == WM_ACTIVATE) return 0;  // The runner otherwise calls SetFocus.
    if (!cm_drop_bar_->token.empty()) {
      // Bypass window_manager's frame insets and CM size limits for the bar.
      if (message == WM_NCCALCSIZE) return 0;
      if (message == WM_GETMINMAXINFO) {
        reinterpret_cast<MINMAXINFO*>(lparam)->ptMinTrackSize = {1, 1};
        return 0;
      }
      if (message == WM_NCHITTEST) return HTCLIENT;
    }
  }
  // Give Flutter, including plugins, an opportunity to handle window messages.
  if (flutter_controller_) {
    std::optional<LRESULT> result =
        flutter_controller_->HandleTopLevelWindowProc(hwnd, message, wparam,
                                                      lparam);
    if (result) {
      return *result;
    }
  }

  // The plugin still needs the new DPI, but both placements are already scaled.
  if (cm_drop_bar_ && message == WM_DPICHANGED) return 0;
  switch (message) {
    case WM_FONTCHANGE:
      flutter_controller_->engine()->ReloadSystemFonts();
      break;
    case WM_TIMER:
      if (wparam == kForceRedrawTimerId) {
        if (!flutter_controller_) {
          KillTimer(hwnd, kForceRedrawTimerId);
        } else if (first_frame_rendered_) {
          // A frame was generated, which does not mean it was presented: if a
          // resize was pending, the gate rejected it (see the comment on
          // kForceRedrawTimerId). One child refresh guarantees a present at the
          // current size. Unconditional because gating it bought nothing: the
          // WM_SIZE that CreateWindow() sends already arrives before the first
          // frame, so the flag this used to check was always set by the time we
          // got here. Doing it unconditionally is safe either way - at worst it
          // is one extra nudge, and it is cheap once the engine is running.
          ForceChildRefresh(flutter_controller_->view()->GetNativeWindow());
          KillTimer(hwnd, kForceRedrawTimerId);
        } else if (++force_redraw_tries_ > kForceRedrawMaxTries) {
          // Not std::cerr: the runner only attaches a console when started from
          // one or under a debugger (see main.cpp), and this fires on end-user
          // machines. OutputDebugString is readable with DebugView there.
          OutputDebugStringA(
              "rustdesk: Flutter window did not render its first frame, "
              "giving up.\n");
          KillTimer(hwnd, kForceRedrawTimerId);
        } else if (force_redraw_tries_ <= kForceRedrawCheapTries) {
          flutter_controller_->ForceRedraw();
        } else {
          ForceChildRefresh(flutter_controller_->view()->GetNativeWindow());
        }
        return 0;
      }
      break;
    case WM_SHOWWINDOW:
      // A window created hidden (e.g. the connection manager) may be shown
      // long after the creation-time force-redraw timer has given up, and
      // FancyZones moves windows exactly when they are shown. Re-arm the
      // protection if the first frame still hasn't been rendered by now (see
      // kForceRedrawTimerId).
      if (wparam == TRUE && !first_frame_rendered_ && flutter_controller_) {
        force_redraw_tries_ = 0;
        SetTimer(hwnd, kForceRedrawTimerId, kForceRedrawIntervalMs, nullptr);
      }
      break;
  }

  return Win32Window::MessageHandler(hwnd, message, wparam, lparam);
}
